//! Read-only example: stay connected across server restarts and network drops.
//!
//! ```sh
//! cargo run --example reconnect [seconds]   # default 60
//! ```
//!
//! Restart the Rex server, or sleep the machine, while this runs and watch the generation change.
//! The client reconnects by itself, but it does not re-attach sessions or replay events: when the
//! generation changes, this loop reads again everything it depends on.
use rex_native_client::{Client, ConnectionState, Endpoint, Error, ReconnectPolicy};
use std::time::Duration;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let seconds: u64 = std::env::args()
        .nth(1)
        .map(|arg| arg.parse())
        .transpose()?
        .unwrap_or(60);

    let policy = ReconnectPolicy::default()
        .with_initial_delay(Duration::from_millis(250))
        .with_max_delay(Duration::from_secs(5))
        .with_max_attempts(None) // keep trying forever
        .with_keepalive(Some(Duration::from_secs(15))); // notice a link that dies silently

    // The first connection is made (and verified against the pinned schema) before this returns,
    // so a wrong endpoint or an incompatible server is a normal error here, not a retry loop.
    let client = Client::connect_reconnecting(Endpoint::local()?, policy).await?;
    println!("connected to {:?}", client.endpoint());

    let mut state = client.watch_connection();
    let deadline = tokio::time::sleep(Duration::from_secs(seconds));
    tokio::pin!(deadline);

    loop {
        // `current` returns an owned copy and marks it seen, so `changed` waits for a newer one.
        let current = state.current();
        match current {
            ConnectionState::Connected {
                generation,
                resumed,
            } => {
                println!("connected (generation {generation}, resumed: {resumed})");
                // Race the call against the deadline so a dead link cannot overrun the run time.
                let listed = tokio::select! {
                    listed = client.session_list() => listed,
                    _ = &mut deadline => break,
                };
                match listed {
                    Ok(list) => {
                        let count = list.sessions.map_or(0, |sessions| sessions.len());
                        println!("  {count} session(s)");
                    }

                    // The link can drop between the state change and this call. The outcome of a
                    // call in flight is unknown and is never retried for you; here a read is safe
                    // to repeat, so just wait for the next state change.
                    Err(Error::ConnectionLost(why)) => println!("  lost mid-call: {why}"),
                    Err(Error::Reconnecting) => println!("  not sent: reconnecting"),
                    Err(error) => return Err(error.into()),
                }
            }
            ConnectionState::Reconnecting { attempt } => {
                println!("connection lost; reconnecting (attempt {attempt})");
            }
            ConnectionState::Closed(reason) => {
                // Terminal: closed by us, refused by an incompatible server, or out of attempts.
                println!("closed: {reason}");
                return Ok(());
            }

            // `ConnectionState` is non-exhaustive: states added later land here.
            other => println!("state: {other:?}"),
        }

        tokio::select! {
            changed = state.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            _ = &mut deadline => break,
        }
    }

    // Closing is idempotent, so this is fine even if the client has already ended.
    client.close().await?;
    Ok(())
}
