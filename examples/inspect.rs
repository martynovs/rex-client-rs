//! Read-only example: verify the schema, then make concurrent strongly typed calls.
use rex_native_client::{Client, Endpoint};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::connect(Endpoint::local()?).await?;

    let (version, sessions) = tokio::join!(client.server_version(), client.session_list(),);

    println!("{}", serde_json::to_string_pretty(&version?)?);
    println!("{}", serde_json::to_string_pretty(&sessions?)?);

    client.close().await?;
    Ok(())
}
