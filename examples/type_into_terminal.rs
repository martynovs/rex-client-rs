//! MUTATING example: type a command into a terminal and read the screen back as text.
//!
//! This types into a real terminal on your Rex server, as if you had typed it. Point it at a
//! terminal you do not mind it writing to, and pass the ids explicitly:
//!
//! ```sh
//! cargo run --example type_into_terminal -- session:<id> block:<id> ["command text"]
//! ```
//!
//! The terminal must be running a POSIX-style shell. After your command the example types
//! `; echo <marker>`, so it can tell when the command has finished: the screen shows the marker
//! once for the typed line and once more when the command is done. A command that ends in `#` or
//! `&` defeats the marker, and the example then reports that it timed out.
//!
//! Only the management API is used: `terminal_write` queues the text and `terminal_format`
//! returns a text snapshot of the screen and scrollback. No terminal data stream is opened.
use rex_native_client::{
    BlockId, Client, Endpoint, Field, SessionId, TerminalFormat,
    api::{
        RexBlobReadRequest, RexBlobReadRequestArgs, RexFormatRequest, RexFormatRequestArgs,
        RexWriteRequest, RexWriteRequestArgs, SessionAttachRequest,
    },
};
use std::time::{Duration, Instant};

/// The whole screen as text. A large screen comes back in parts: the first reply carries the
/// start and an `id` for the rest, which `terminal_blob_read` returns from a byte offset.
async fn read_screen(
    client: &Client,
    read: &RexFormatRequest,
    session: &SessionId,
    block: &BlockId,
) -> Result<String, Box<dyn std::error::Error>> {
    let reply = client.terminal_format(read).await?;
    let mut screen = reply.content;
    if let Field::Present(id) = reply.id {
        loop {
            // Resume where the text received so far ends; the offset counts bytes.
            let more = RexBlobReadRequest::new(
                RexBlobReadRequestArgs::new()
                    .with_id(id)
                    .with_offset(screen.len() as u64),
                block,
                session,
            );
            let part = client.terminal_blob_read(&more).await?;
            screen.push_str(&part.data);
            if part.eof || part.data.is_empty() {
                break;
            }
        }
    }
    Ok(screen)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: type_into_terminal session:<id> block:<id> [command]";
    let session = SessionId::parse(args.next().ok_or(usage)?)?;
    let block = BlockId::parse(args.next().ok_or(usage)?)?;

    // A marker we can recognise on the screen. The shell echoes the typed line, so the marker
    // appears once when typed and once more only after everything before it has finished.
    let marker = format!("rex-native-client-{}", std::process::id());
    let command = match args.next() {
        Some(text) => format!("{text}; echo {marker}\n"),
        None => format!("echo {marker}\n"),
    };

    let client = Client::connect(Endpoint::local()?).await?;
    // Rex requires this connection to attach before it can call block methods.
    client
        .session_attach(&SessionAttachRequest::new(&session))
        .await?;

    let read = RexFormatRequest::new(
        RexFormatRequestArgs::new()
            .with_format(TerminalFormat::Text) // or Html, or Vt for colours and control sequences
            .with_trim(true)
            .with_unwrap(true),
        &block,
        &session,
    );
    // `\n` is typed like any other key. The call returns once the text is queued, not once the
    // program has read it, so the screen has not changed yet when this returns.
    let write = RexWriteRequest::new(RexWriteRequestArgs::new(&command), &block, &session);
    let queued = client.terminal_write(&write).await?;
    println!("queued {:?} bytes", queued.bytes_written);

    // The screen is a snapshot, not a stream, so poll until it shows what we expect, or give up.
    let give_up = Instant::now() + Duration::from_secs(5);
    let (screen, finished) = loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let content = read_screen(&client, &read, &session, &block).await?;
        let finished = content.matches(&marker).count() >= 2;
        if finished || Instant::now() >= give_up {
            break (content, finished);
        }
    };
    if !finished {
        eprintln!(
            "warning: the end marker did not appear within 5 s, so the command may still be \
             running (or the terminal is not a POSIX shell); the screen below may be incomplete"
        );
    }

    // Large screens can come back in parts (`id` set); this example prints just the first part.
    let tail: Vec<&str> = screen.lines().rev().take(15).collect();
    println!("--- last lines of the screen ---");
    for line in tail.into_iter().rev() {
        println!("{line}");
    }

    client.close().await?;
    Ok(())
}
