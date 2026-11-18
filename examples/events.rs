//! Attach to a session and print what happens in it, with typed block events decoded.
//!
//! ```sh
//! cargo run --example events -- session:<id> [seconds]   # default 30
//! ```
//!
//! Attaching starts event delivery to this client and returns the session's current view; it does
//! not modify the session. Find a session id with `cargo run --example inspect` or `rex ls`.
use rex_native_client::{
    Client, Endpoint, SessionId,
    api::{self, SessionAttachRequest, block_events},
};
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;

type Failure = Box<dyn std::error::Error>;

/// Attaches and returns `(generation, seq)`: where in the event stream the attach snapshot is
/// current. Sequence numbers restart on each connection, so the pair is what orders events.
///
/// `call_with_seq` also returns the reply's sequence number. The attach reply is a snapshot as of
/// that number, so events up to it are already reflected in the snapshot.
async fn attach(client: &Client, session: &SessionId) -> Result<(u64, u64), Failure> {
    let reply = client
        .call_with_seq::<api::methods::SessionAttach>(&SessionAttachRequest::new(session))
        .await?;
    println!(
        "attached as {} (snapshot at seq {}, session revision {})",
        reply.value.client_id, reply.seq, reply.value.view.revision
    );
    Ok((reply.generation, reply.seq))
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    let mut args = std::env::args().skip(1);
    let session = SessionId::parse(args.next().ok_or("usage: events session:<id> [seconds]")?)?;
    let seconds: u64 = args
        .next()
        .map(|arg| arg.parse())
        .transpose()?
        .unwrap_or(30);

    let client = Client::connect(Endpoint::local()?).await?;

    // Subscribe first, so no event that arrives while attaching is missed.
    let mut events = client.subscribe();
    let mut snapshot = attach(&client, &session).await?;
    println!("watching for {seconds}s...");

    let watch = async {
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                // Falling behind loses events. The cure is a fresh snapshot: attach again, and
                // skip whatever the new snapshot already covers.
                Err(RecvError::Lagged(missed)) => {
                    println!("fell behind by {missed} event(s); re-attaching to resynchronise");
                    snapshot = attach(&client, &session).await?;
                    continue;
                }
                Err(RecvError::Closed) => {
                    println!("connection ended");
                    break;
                }
            };
            if (event.generation, event.seq) <= snapshot {
                continue; // already part of the attach snapshot
            }

            // Typed decoding: `Ok(None)` means "not that event", not an error.
            if let Some(title) =
                client.decode_block_event::<block_events::RexTitleChanged>(&event)?
            {
                println!("[{}] title changed: {}", event.seq, title.title);
            } else if let Some(ports) =
                client.decode_block_event::<block_events::RexPortsChanged>(&event)?
            {
                println!("[{}] listening ports changed: {ports:?}", event.seq);
            } else {
                // Everything else stays available as the raw envelope.
                println!("[{}] {}", event.seq, event.payload["type"]);
            }
        }
        Ok::<(), Failure>(())
    };

    // The deadline is the normal way out; only a failed attach or decode is worth reporting.
    if let Ok(result) = tokio::time::timeout(Duration::from_secs(seconds), watch).await {
        result?;
    }

    client.close().await?;
    Ok(())
}
