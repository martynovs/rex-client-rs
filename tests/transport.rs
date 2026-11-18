use futures_util::{SinkExt, StreamExt};
use rex_native_client::{Client, Endpoint, Error, api};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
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
    ws.send(Message::text(json!({"type":"welcome","protocol":"rex.control.v1","api_revision":api::API_REVISION,"limits":{"max_message_bytes":1048576},"client":{"id":"client:test","reconnect_token":"secret"}}).to_string())).await.unwrap();
    ws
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
    assert_eq!(events.recv().await.unwrap().seq, 1);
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

    c.close().await.unwrap();
}
