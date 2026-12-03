#[path = "transport/reconnect.rs"]
mod reconnect;

#[path = "transport/protocol.rs"]
mod protocol;

#[path = "transport/discovery.rs"]
mod discovery;

#[path = "transport/typed.rs"]
mod typed;

use futures_util::{SinkExt, StreamExt};
use rex_native_client::{
    Client, ClientId, ConnectionState, Endpoint, Error, ReconnectPolicy, ReconnectToken, api,
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tokio::net::{UnixListener, UnixStream};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
    },
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn listener() -> (UnixListener, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "rex-rs-{}-{}.sock",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    (UnixListener::bind(&path).unwrap(), path)
}

// tungstenite requires this callback's HTTP error response type.
#[allow(clippy::result_large_err)]
async fn accept(listener: UnixListener) -> WebSocketStream<UnixStream> {
    accept_on(&listener, "secret", false).await.0
}

// Accepts one connection and returns it with the client's hello, before any welcome is sent.
#[allow(clippy::result_large_err)]
async fn accept_hello(listener: &UnixListener) -> (WebSocketStream<UnixStream>, Value) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut ws = tokio_tungstenite::accept_hdr_async(stream, |req: &Request, mut res: Response| {
        assert_eq!(req.uri().path(), "/api/control");
        assert_eq!(req.headers()["Sec-WebSocket-Protocol"], "rex.control.v1");
        res.headers_mut()
            .insert("Sec-WebSocket-Protocol", "rex.control.v1".parse().unwrap());
        Ok(res)
    })
    .await
    .unwrap();
    let hello: Value =
        serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(hello["api_revision"], api::API_REVISION);
    assert_eq!(hello["api_min_revision"], api::API_REVISION);
    (ws, hello)
}

async fn accept_on(
    listener: &UnixListener,
    token: &str,
    resumed: bool,
) -> (WebSocketStream<UnixStream>, Value) {
    let (mut ws, hello) = accept_hello(listener).await;
    // An empty token means the server issues none.
    let mut client = json!({"id":"client:test","resumed":resumed});
    if !token.is_empty() {
        client["reconnect_token"] = token.into();
    }
    ws.send(Message::text(json!({"type":"welcome","protocol":"rex.control.v1","api_revision":api::API_REVISION,"limits":{"max_message_bytes":1048576},"client":client}).to_string())).await.unwrap();
    (ws, hello)
}

async fn recv(ws: &mut WebSocketStream<UnixStream>) -> Value {
    serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap()
}

async fn send(ws: &mut WebSocketStream<UnixStream>, v: Value) {
    ws.send(Message::text(v.to_string())).await.unwrap();
}

#[tokio::test]
async fn concurrent_out_of_order_and_events() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let mut ws = accept(listener).await;
        let a = recv(&mut ws).await;
        let b = recv(&mut ws).await;
        send(
            &mut ws,
            json!({"type":"event","seq":1,"payload":{"type":"test","payload":{}}}),
        )
        .await;
        for request in [b, a] {
            send(&mut ws,json!({"type":"response","id":request["id"],"seq":1,"payload":{"method":request["method"]}})).await;
        }
        let _ = ws.next().await;
    });
    let c = Client::connect_for_capture(Endpoint::Unix(path.clone()), None)
        .await
        .unwrap();
    let mut events = c.subscribe();
    let (a, b) = tokio::join!(
        c.call_unchecked_raw("first", json!({})),
        c.call_unchecked_raw("second", json!({}))
    );
    assert_eq!(a.unwrap().value["method"], "first");
    assert_eq!(b.unwrap().value["method"], "second");
    let event = events.recv().await.unwrap();
    assert_eq!((event.generation, event.seq), (1, 1));
    c.close().await.unwrap();
    server.await.unwrap();
    assert!(events.recv().await.is_err());
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn timeout_does_not_retry_or_misroute_late_reply() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let mut ws = accept(listener).await;
        let a = recv(&mut ws).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        send(
            &mut ws,
            json!({"type":"response","id":a["id"],"seq":0,"payload":{"late":true}}),
        )
        .await;
        let b = recv(&mut ws).await;
        assert_ne!(a["id"], b["id"]);
        send(
            &mut ws,
            json!({"type":"response","id":b["id"],"seq":0,"payload":{"correct":true}}),
        )
        .await;
        let _ = ws.next().await;
    });
    let c = Client::connect_for_capture(Endpoint::Unix(path.clone()), None)
        .await
        .unwrap();
    let short = c.clone().with_timeout(Duration::from_millis(30));
    assert!(matches!(
        short.call_unchecked_raw("slow", json!({})).await,
        Err(Error::Timeout)
    ));
    assert_eq!(
        c.call_unchecked_raw("next", json!({})).await.unwrap().value["correct"],
        true
    );
    c.close().await.unwrap();
    server.await.unwrap();
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn sequence_gap_fails_pending_calls() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let mut ws = accept(listener).await;
        let _ = recv(&mut ws).await;
        send(&mut ws, json!({"type":"event","seq":2,"payload":{}})).await;
    });
    let c = Client::connect_for_capture(Endpoint::Unix(path.clone()), None)
        .await
        .unwrap();
    let error = c
        .call_unchecked_raw("test", json!({}))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("sequence gap"));
    server.await.unwrap();
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
#[ignore = "read-only integration test: needs a live matching Rex server"]
async fn live_read_only_contract_and_concurrent_calls() {
    let c = Client::connect(Endpoint::local().unwrap()).await.unwrap();
    let (version, sessions) = tokio::join!(c.server_version(), c.session_list());
    assert_eq!(
        version.unwrap().api_revision,
        rex_native_client::Field::Present(api::API_REVISION as u64)
    );
    let _ = sessions.unwrap();

    let identity = c.server_whoami().await.unwrap();
    assert_eq!(
        identity.principal.kind,
        rex_native_client::PrincipalKind::Peer
    );
    let gid: rex_native_client::Field<Option<rex_native_client::Gid>> = identity.principal.gid;
    assert!(matches!(gid, rex_native_client::Field::Present(Some(_))));

    // The id from the handshake must be the same typed id the server lists for this connection.
    let mine = c.client_id().expect("welcome carries a client id");
    let listed = c
        .client_list(&api::ClientListRequest::new())
        .await
        .unwrap()
        .clients
        .unwrap_or_default();
    assert!(listed.iter().any(|client| client.client_id == mine));

    c.close().await.unwrap();
}

// Answers the three discovery calls that `connect`-style verification makes, from the pinned
// snapshot. `tweak` may alter a payload to simulate a different server.
async fn serve_contract_with(
    ws: &mut WebSocketStream<UnixStream>,
    tweak: impl Fn(&str, &mut Value),
) {
    let snapshot: Value = serde_json::from_str(rex_native_client::SNAPSHOT).unwrap();
    for _ in 0..3 {
        let request = recv(ws).await;
        let key = match request["method"].as_str().unwrap() {
            "help.all" => "help",
            "block_creator.list" => "creators",
            "server.version" => "version",
            other => panic!("unexpected verification call {other}"),
        };
        let mut payload = snapshot[key].clone();
        tweak(key, &mut payload);
        send(
            ws,
            json!({"type":"response","id":request["id"],"seq":0,"payload":payload}),
        )
        .await;
    }
}

async fn serve_contract(ws: &mut WebSocketStream<UnixStream>) {
    serve_contract_with(ws, |_, _| {}).await;
}

fn quick_policy(max_attempts: Option<u32>) -> ReconnectPolicy {
    ReconnectPolicy::default()
        .with_initial_delay(Duration::from_millis(10))
        .with_max_delay(Duration::from_millis(40))
        .with_max_attempts(max_attempts)
        // Count-based refusal tolerance in tests; the time window has its own test.
        .with_refusal_grace(Duration::ZERO)
}

async fn until(
    client: &Client,
    mut accept: impl FnMut(&ConnectionState) -> bool,
) -> ConnectionState {
    let mut watch = client.watch_connection();
    tokio::time::timeout(Duration::from_secs(10), watch.wait_for(|s| accept(s)))
        .await
        .expect("state not reached")
        .unwrap()
}

// Makes later connection attempts fail fast instead of hanging on an unaccepted socket.
fn take_server_away(listener: UnixListener, path: &std::path::Path) {
    drop(listener);
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
#[ignore = "read-only integration test: needs a live matching Rex server"]
async fn live_keepalive_keeps_a_healthy_connection_and_it_stays_usable() {
    // A 100 ms keepalive means a server that did not answer pings would be declared dead
    // (and reconnected, bumping the generation) within about 300 ms.
    let policy = ReconnectPolicy::default().with_keepalive(Some(Duration::from_millis(100)));
    let c = Client::connect_reconnecting(Endpoint::local().unwrap(), policy)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        c.connection_state(),
        ConnectionState::Connected {
            generation: 1,
            resumed: false
        }
    );
    assert!(c.server_version().await.is_ok());
    c.close().await.unwrap();
}
