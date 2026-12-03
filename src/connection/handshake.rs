use super::{Text, Welcome, close_quietly, decode_response, next_text};
use crate::{
    ClientId, Endpoint, Error, ReconnectToken, Result, api,
    discovery::{VERIFY_METHODS, check_off_thread},
    endpoint::{LOCAL_MESSAGE_LIMIT, Socket, socket, transport},
};
use futures_util::SinkExt;
use serde_json::{Value, json};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

/// Opens a new connection with the newest token and, when asked, verifies it. Returns frames that
/// arrived during verification so the connection loop can process them in order.
///
/// `latest_token` is updated as soon as the server issues a token, even if verification then
/// fails, so the next attempt presents it. That is internal bookkeeping: the token the client
/// reports publicly only changes when a connection is accepted.
pub(super) async fn reestablish(
    endpoint: &Endpoint,
    latest_token: &mut Option<ReconnectToken>,
) -> Result<(Socket, Welcome, Vec<Text>)> {
    // Lenient about the client id: the first connection already proved this server's format, and
    // the id is informational, so an odd one must not end a client that is otherwise working.
    let (mut ws, welcome) = handshake(endpoint, latest_token.as_ref(), false).await?;
    if let Some(issued) = &welcome.reconnect_token {
        *latest_token = Some(issued.clone());
    }
    let mut backlog = Vec::new();
    verify_socket(&mut ws, &mut backlog).await?;
    Ok((ws, welcome, backlog))
}

/// Checks a fresh connection against the pinned revision and schema before any request is
/// accepted, keeping events that arrive meanwhile in `backlog`.
pub(crate) async fn verify_socket(ws: &mut Socket, backlog: &mut Vec<Text>) -> Result<()> {
    let result = async {
        let [help, creators, version] = VERIFY_METHODS;
        let help = raw_call(ws, "verify-1", help, backlog).await?;
        let creators = raw_call(ws, "verify-2", creators, backlog).await?;
        let version = raw_call(ws, "verify-3", version, backlog).await?;
        check_off_thread(help, creators, version).await
    }
    .await;
    if result.is_err() {
        close_quietly(ws).await;
    }
    result
}

/// Opens the control socket and exchanges hello/welcome. With `strict`, a welcome whose client id
/// is not a valid `ClientId` is a protocol error; without it (schema capture) the id is dropped,
/// because capture must still work against a server this build does not fully understand.
///
/// Callers pass whether the connection is contract-verified: a verified connection is strict, a
/// bootstrap one is lenient. They are one mode on purpose, not two independent switches.
pub(crate) async fn handshake(
    endpoint: &Endpoint,
    reconnect_token: Option<&ReconnectToken>,
    strict: bool,
) -> Result<(Socket, Welcome)> {
    let mut ws = tokio::time::timeout(
        Duration::from_secs(10),
        socket(endpoint, "/api/control", "rex.control.v1"),
    )
    .await
    .map_err(|_| Error::Timeout)??;
    match exchange_hello(&mut ws, reconnect_token, strict).await {
        Ok(welcome) => Ok((ws, welcome)),
        Err(error) => {
            close_quietly(&mut ws).await;
            Err(error)
        }
    }
}

/// The hello/welcome exchange on an open socket. See [`handshake`] for `strict`.
async fn exchange_hello(
    ws: &mut Socket,
    reconnect_token: Option<&ReconnectToken>,
    strict: bool,
) -> Result<Welcome> {
    let mut hello = json!({"type":"hello","api_revision":api::API_REVISION,"api_min_revision":api::API_REVISION,
        "client":{"kind":"agent","name":"rex-native-client","version":env!("CARGO_PKG_VERSION")}});
    if let Some(token) = reconnect_token {
        hello["reconnect_token"] = token.expose().into();
    }
    let hello = serde_json::to_string(&hello)?;
    if hello.len() >= 512 {
        return Err(Error::Protocol("hello must be under 512 bytes".into()));
    }
    ws.send(Message::text(hello)).await.map_err(transport)?;
    // A server that is starting, stopping, or behind a proxy that gives up closes the socket here;
    // that surfaces as `Closed`, which says nothing about compatibility and is retried.
    let welcome = tokio::time::timeout(Duration::from_secs(5), next_text(ws))
        .await
        .map_err(|_| Error::Timeout)??;
    let welcome: Value = serde_json::from_str(&welcome)?;
    if welcome["type"] != "welcome"
        || welcome["protocol"] != "rex.control.v1"
        || welcome["api_revision"].as_u64() != Some(api::API_REVISION.into())
    {
        return Err(Error::Protocol(
            "unexpected welcome/protocol/revision; rebuild from server schema".into(),
        ));
    }
    let max = welcome
        .pointer("/limits/max_message_bytes")
        .and_then(Value::as_u64)
        .filter(|n| *n >= 65536)
        .ok_or_else(|| Error::Protocol("invalid welcome limits".into()))? as usize;
    let client_id = match welcome.pointer("/client/id").and_then(Value::as_str) {
        None => None,
        Some(id) => match ClientId::parse(id) {
            Ok(id) => Some(id),
            Err(e) if strict => {
                return Err(Error::Protocol(format!("welcome client id: {e}")));
            }
            Err(_) => None,
        },
    };
    let welcome = Welcome {
        revision: api::API_REVISION,
        max_message_bytes: max.min(LOCAL_MESSAGE_LIMIT),
        client_id,
        reconnect_token: welcome
            .pointer("/client/reconnect_token")
            .and_then(Value::as_str)
            .map(ReconnectToken::new),
        resumed: welcome
            .pointer("/client/resumed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };
    Ok(welcome)
}

/// Frames buffered while verifying a fresh connection; more than this is a misbehaving peer.
const MAX_VERIFY_BACKLOG: usize = 1024;

/// ...and by size, since a single frame may be up to the 1 MiB message limit.
const MAX_VERIFY_BACKLOG_BYTES: usize = 8 * 1024 * 1024;

/// One request/response on a socket that no connection loop owns yet. Events that arrive
/// meanwhile are kept in `backlog` (in order) rather than dropped, so sequence numbers stay
/// contiguous.
async fn raw_call(
    ws: &mut Socket,
    id: &str,
    method: &str,
    backlog: &mut Vec<Text>,
) -> Result<Value> {
    let request = json!({"type":"request","id":id,"method":method,"payload":{}}).to_string();
    tokio::time::timeout(Duration::from_secs(15), async {
        ws.send(Message::text(request)).await.map_err(transport)?;
        loop {
            let text = next_text(ws).await?;
            let message: Value = serde_json::from_str(&text)?;
            match message.get("type").and_then(Value::as_str) {
                Some("response") if message["id"] == id => {
                    // Only the value is used here, so the generation does not matter.
                    return decode_response(&message, 0)?.map(|reply| reply.value);
                }
                Some("event") => {
                    let queued: usize = backlog.iter().map(|frame| frame.len()).sum();
                    if backlog.len() >= MAX_VERIFY_BACKLOG
                        || queued + text.len() > MAX_VERIFY_BACKLOG_BYTES
                    {
                        // A flood on a fresh connection is a property of this connection, not
                        // of compatibility: try another.
                        return Err(Error::Closed(
                            "too many events while verifying the connection".into(),
                        ));
                    }
                    backlog.push(text);
                }
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| Error::Timeout)?
}
