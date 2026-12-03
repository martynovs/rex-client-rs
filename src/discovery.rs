use super::{Client, Endpoint, Error, Result, api};
use crate::endpoint::{service_url, transport};
use serde_json::{Value, json};
use std::time::Duration;

/// The calls whose answers fingerprint the live schema, in the order `check_live_contract`
/// takes them. Both the explicit check and the connection check use this list.
pub(super) const VERIFY_METHODS: [&str; 3] = ["help.all", "block_creator.list", "server.version"];

/// Compiling the live schema is CPU-heavy; keep it off the async worker.
pub(super) async fn check_off_thread(help: Value, creators: Value, version: Value) -> Result<()> {
    tokio::task::spawn_blocking(move || check_live_contract(help, creators, version))
        .await
        .map_err(|e| Error::Schema(format!("contract check did not complete: {e}")))?
}

fn check_live_contract(help: Value, creators: Value, version: Value) -> Result<()> {
    let live = rex_schema::Snapshot {
        format_version: 1,
        protocol: "rex.control.v1".into(),
        help,
        creators,
        version,
    };
    let live_generated = rex_schema::generate(&live).map_err(Error::Schema)?;
    if live.revision().map_err(Error::Schema)? != api::API_REVISION as u64
        || live_generated.manifest.fingerprint != api::SCHEMA_FINGERPRINT
    {
        return Err(Error::Schema(
            "live server differs from pinned schema; capture, check drift, review, and rebuild"
                .into(),
        ));
    }
    Ok(())
}

fn redact_creator_runtime_metadata(creators: &mut Value) -> Result<()> {
    let entries = creators
        .get_mut("creators")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| Error::Schema("creator discovery has no creators array".into()))?;
    for creator in entries {
        let object = creator
            .as_object_mut()
            .ok_or_else(|| Error::Schema("creator discovery entry is not an object".into()))?;
        object.remove("host_id");
    }
    Ok(())
}

/// Capture live HTTP schemas and server metadata. No shell/CLI execution.
/// Omits runtime creator host IDs from the persisted snapshot.
/// Uses the compiled wire revision for bootstrap; capture fails if it is no longer supported.
pub async fn capture(endpoint: Endpoint) -> Result<rex_schema::Snapshot> {
    let help = fetch_http_help(&endpoint).await?;
    let client = Client::connect_for_capture(endpoint, None).await?;
    let result = capture_contract(&client, help).await;
    let closed = client.close().await;
    let snapshot = result?;
    closed?;
    Ok(snapshot)
}

async fn fetch_http_help(endpoint: &Endpoint) -> Result<Value> {
    let (http, url) = http_discovery(endpoint)?;
    let response = http.get(url).send().await.map_err(transport)?;
    decode_help(response).await
}

async fn decode_help(response: reqwest::Response) -> Result<Value> {
    let response = response.error_for_status().map_err(transport)?;
    response.json().await.map_err(transport)
}

fn http_discovery(endpoint: &Endpoint) -> Result<(reqwest::Client, String)> {
    let builder = reqwest::Client::builder().timeout(Duration::from_secs(15));
    let (builder, url) = match endpoint {
        Endpoint::Unix(path) => (
            builder.unix_socket(path.clone()),
            "http://localhost/api/help".into(),
        ),
        Endpoint::Url(base) => (
            builder,
            service_url(base, "/api/help", "http", "https")?.to_string(),
        ),
    };
    Ok((builder.build().map_err(transport)?, url))
}

async fn capture_contract(client: &Client, help: Value) -> Result<rex_schema::Snapshot> {
    let snapshot = capture_snapshot(client, help).await?;
    // Detect a restart/plugin/schema change between HTTP and control discovery.
    let native_help = discovery_call(client, "help.all").await?;
    compare_help(&snapshot, native_help)?;
    let after = discovery_call(client, "server.version").await?;
    if after != snapshot.version {
        return Err(Error::Schema(
            "server version changed during capture; retry capture".into(),
        ));
    }
    Ok(snapshot)
}

async fn capture_snapshot(client: &Client, help: Value) -> Result<rex_schema::Snapshot> {
    let version = discovery_call(client, "server.version").await?;
    let mut creators = discovery_call(client, "block_creator.list").await?;
    redact_creator_runtime_metadata(&mut creators)?;
    let snapshot = rex_schema::Snapshot {
        format_version: 1,
        protocol: "rex.control.v1".into(),
        version,
        help,
        creators,
    };
    rex_schema::generate(&snapshot).map_err(Error::Schema)?;
    Ok(snapshot)
}

async fn discovery_call(client: &Client, method: &str) -> Result<Value> {
    client
        .call_unchecked_raw(method, json!({}))
        .await
        .map(|reply| reply.value)
}

fn compare_help(snapshot: &rex_schema::Snapshot, native_help: Value) -> Result<()> {
    let native = rex_schema::Snapshot {
        help: native_help,
        ..snapshot.clone()
    };
    if native.fingerprint().map_err(Error::Schema)?
        != snapshot.fingerprint().map_err(Error::Schema)?
    {
        return Err(Error::Schema("HTTP/control discovery disagrees; server may have changed during capture; retry capture".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_redaction_removes_only_runtime_identity() {
        let mut creators = json!({"creators":[{
            "name":"test", "host_id":"local-machine-identity",
            "api":{"methods":{"info":{"output_schema":{"properties":{"host_id":{"type":"string"}}}}}}
        }]});
        redact_creator_runtime_metadata(&mut creators).unwrap();
        assert!(creators["creators"][0].get("host_id").is_none());
        assert_eq!(
            creators.pointer("/creators/0/api/methods/info/output_schema/properties/host_id/type"),
            Some(&json!("string"))
        );
    }
}
