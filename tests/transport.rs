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
async fn reconnects_with_token_reverifies_and_restarts_event_sequence() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, hello) = accept_on(&listener, "t1", false).await;
        assert!(hello.get("reconnect_token").is_none());
        serve_contract(&mut ws).await;
        assert_eq!(recv(&mut ws).await["method"], "slow");
        drop(ws);

        let (mut ws, hello) = accept_on(&listener, "t2", true).await;
        assert_eq!(hello["reconnect_token"], "t1");
        serve_contract(&mut ws).await;
        // Sequence numbers restart per connection; this must not look like a gap.
        send(
            &mut ws,
            json!({"type":"event","seq":1,"payload":{"type":"test","payload":{}}}),
        )
        .await;
        let request = recv(&mut ws).await;
        assert_eq!(request["method"], "after");
        send(
            &mut ws,
            json!({"type":"response","id":request["id"],"seq":1,"payload":{"ok":true}}),
        )
        .await;
        let _ = ws.next().await;
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    assert_eq!(
        c.connection_state(),
        ConnectionState::Connected {
            generation: 1,
            resumed: false
        }
    );
    assert_eq!(c.reconnect_token(), Some(ReconnectToken::new("t1")));
    assert_eq!(c.client_id(), Some(ClientId::parse("client:test").unwrap()));
    assert!(!format!("{:?}", c.reconnect_token()).contains("t1"));
    let mut events = c.subscribe();

    let lost = c.call_unchecked_raw("slow", json!({})).await.unwrap_err();
    assert!(matches!(lost, Error::ConnectionLost(_)), "{lost:?}");

    let state = until(&c, |s| {
        matches!(s, ConnectionState::Connected { generation: 2, .. })
    })
    .await;
    assert_eq!(
        state,
        ConnectionState::Connected {
            generation: 2,
            resumed: true
        }
    );
    assert!(c.resumed());
    assert_eq!(c.reconnect_token(), Some(ReconnectToken::new("t2")));
    let event = events.recv().await.unwrap();
    assert_eq!((event.generation, event.seq), (2, 1));
    let reply = c.call_unchecked_raw("after", json!({})).await.unwrap();
    assert_eq!(reply.value["ok"], true);
    // The reply says which connection it came from, so it can be ordered against events.
    assert_eq!(reply.generation, 2);
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn calls_are_refused_not_queued_while_reconnecting_and_close_stops_it() {
    let (listener, path) = listener();
    let server_path = path.clone();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        take_server_away(listener, &server_path);
        drop(ws);
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    until(&c, |s| matches!(s, ConnectionState::Reconnecting { .. })).await;
    assert!(matches!(
        c.call_unchecked_raw("x", json!({})).await,
        Err(Error::Reconnecting)
    ));
    c.close().await.unwrap();
    assert_eq!(
        c.connection_state(),
        ConnectionState::Closed("client closed".into())
    );
    server.await.unwrap();
}

#[tokio::test]
async fn gives_up_after_max_attempts() {
    let (listener, path) = listener();
    let server_path = path.clone();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        take_server_away(listener, &server_path);
        drop(ws);
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(Some(2)))
        .await
        .unwrap();
    let ConnectionState::Closed(reason) =
        until(&c, |s| matches!(s, ConnectionState::Closed(_))).await
    else {
        unreachable!()
    };
    assert!(
        reason.contains("gave up reconnecting after 2 attempts"),
        "{reason}"
    );
    // A client that has ended says why, not just that its dispatcher is gone.
    let error = c.call_unchecked_raw("x", json!({})).await.unwrap_err();
    assert!(
        matches!(&error, Error::Closed(why) if why.contains("gave up reconnecting")),
        "{error:?}"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn incompatible_server_stops_instead_of_retrying() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);
        let (mut ws, _) = accept_hello(&listener).await;
        send(&mut ws, json!({"type":"welcome","protocol":"rex.control.v1","api_revision":api::API_REVISION + 1,"limits":{"max_message_bytes":1048576}})).await;
        // A second attempt would block here; the client must not make one.
        assert!(
            tokio::time::timeout(Duration::from_millis(300), listener.accept())
                .await
                .is_err()
        );
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    let ConnectionState::Closed(reason) =
        until(&c, |s| matches!(s, ConnectionState::Closed(_))).await
    else {
        unreachable!()
    };
    assert!(reason.contains("reconnect refused"), "{reason}");
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn changed_contract_after_reconnect_is_refused() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);
        // Still different after the bounded extra tries (one attempt plus three retries).
        for _ in 0..4 {
            let (mut ws, _) = accept_on(&listener, "t2", true).await;
            serve_contract_with(&mut ws, |key, payload| {
                if key == "version" {
                    payload["api_revision"] = json!(api::API_REVISION + 1);
                }
            })
            .await;
            drop(ws);
        }
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    let ConnectionState::Closed(reason) =
        until(&c, |s| matches!(s, ConnectionState::Closed(_))).await
    else {
        unreachable!()
    };
    assert!(
        reason.contains("reconnect refused") && reason.contains("differs from pinned"),
        "{reason}"
    );
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn plain_connect_does_not_reconnect() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);
    });
    let c = Client::connect(Endpoint::Unix(path.clone())).await.unwrap();
    assert!(matches!(
        until(&c, |s| matches!(s, ConnectionState::Closed(_))).await,
        ConnectionState::Closed(_)
    ));
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn socket_closed_before_welcome_is_retried_not_fatal() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);
        // A server that is restarting accepts the upgrade and hangs up before the welcome.
        let (ws, _) = accept_hello(&listener).await;
        drop(ws);
        let (mut ws, _) = accept_on(&listener, "t2", true).await;
        serve_contract(&mut ws).await;
        let _ = ws.next().await;
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    until(&c, |s| {
        matches!(s, ConnectionState::Connected { generation: 2, .. })
    })
    .await;
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn flapping_server_is_backed_off_and_given_up_on() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        // The first connection plus four reconnects, each accepted, verified, then dropped.
        let mut accepted = 0;
        for _ in 0..5 {
            let (mut ws, _) = accept_on(&listener, "t", false).await;
            serve_contract(&mut ws).await;
            accepted += 1;
            drop(ws);
        }
        accepted
    });
    // A long max_delay means a connection that lives for milliseconds never counts as stable.
    let policy = ReconnectPolicy::default()
        .with_initial_delay(Duration::from_millis(5))
        .with_max_delay(Duration::from_secs(5))
        .with_max_attempts(Some(4));
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), policy)
        .await
        .unwrap();
    let ConnectionState::Closed(reason) =
        until(&c, |s| matches!(s, ConnectionState::Closed(_))).await
    else {
        unreachable!()
    };
    assert!(
        reason.contains("gave up reconnecting after 4 attempts"),
        "{reason}"
    );
    // Closing a client that has already given up is not an error.
    c.close().await.unwrap();
    assert_eq!(server.await.unwrap(), 5);
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn events_during_verification_are_delivered_in_order() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);

        let (mut ws, _) = accept_on(&listener, "t2", true).await;
        let snapshot: Value = serde_json::from_str(rex_native_client::SNAPSHOT).unwrap();
        for (i, key) in ["help", "creators", "version"].into_iter().enumerate() {
            let request = recv(&mut ws).await;
            if i == 0 {
                // An event lands between the welcome and the end of verification.
                send(
                    &mut ws,
                    json!({"type":"event","seq":1,"payload":{"type":"early","payload":{}}}),
                )
                .await;
            }
            send(
                &mut ws,
                json!({"type":"response","id":request["id"],"seq":0,"payload":snapshot[key]}),
            )
            .await;
        }
        send(
            &mut ws,
            json!({"type":"event","seq":2,"payload":{"type":"late","payload":{}}}),
        )
        .await;
        let _ = ws.next().await;
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    let mut events = c.subscribe();
    until(&c, |s| {
        matches!(s, ConnectionState::Connected { generation: 2, .. })
    })
    .await;
    let first = events.recv().await.unwrap();
    let second = events.recv().await.unwrap();
    assert_eq!((first.generation, first.seq), (2, 1));
    assert_eq!((second.generation, second.seq), (2, 2));
    // No sequence gap, so no second reconnect.
    assert_eq!(
        c.connection_state(),
        ConnectionState::Connected {
            generation: 2,
            resumed: true
        }
    );
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn newest_token_survives_a_failure_after_the_handshake() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, hello) = accept_on(&listener, "t1", false).await;
        assert!(hello.get("reconnect_token").is_none());
        serve_contract(&mut ws).await;
        drop(ws);

        // The server issues t2, then the connection dies before verification finishes.
        let (mut ws, hello) = accept_on(&listener, "t2", true).await;
        assert_eq!(hello["reconnect_token"], "t1");
        let _ = recv(&mut ws).await;
        drop(ws);

        // The next attempt must present t2, not the stale t1.
        let (mut ws, hello) = accept_on(&listener, "t3", true).await;
        assert_eq!(hello["reconnect_token"], "t2");
        serve_contract(&mut ws).await;
        let _ = ws.next().await;
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    until(&c, |s| {
        matches!(s, ConnectionState::Connected { generation: 2, .. })
    })
    .await;
    assert_eq!(c.reconnect_token(), Some(ReconnectToken::new("t3")));
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn capture_tolerates_an_unrecognised_client_id_but_connect_does_not() {
    for strict in [false, true] {
        let (listener, path) = listener();
        let server = tokio::spawn(async move {
            let (mut ws, _) = accept_hello(&listener).await;
            send(&mut ws, json!({"type":"welcome","protocol":"rex.control.v1","api_revision":api::API_REVISION,"limits":{"max_message_bytes":1048576},"client":{"id":"not-a-client-id"}})).await;
            let _ = ws.next().await;
        });
        let endpoint = Endpoint::Unix(path.clone());
        if strict {
            let error = Client::connect(endpoint).await.err().unwrap();
            assert!(matches!(error, Error::Protocol(_)), "{error:?}");
        } else {
            let c = Client::connect_for_capture(endpoint, None).await.unwrap();
            assert_eq!(c.client_id(), None);
            c.close().await.unwrap();
        }
        server.await.unwrap();
        let _ = std::fs::remove_file(path);
    }
}

#[tokio::test]
async fn partial_schema_while_the_server_starts_is_retried() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);

        // First answer after the restart is incomplete (creators still loading)...
        let (mut ws, _) = accept_on(&listener, "t2", true).await;
        serve_contract_with(&mut ws, |key, payload| {
            if key == "creators" {
                payload["creators"] = json!([]);
            }
        })
        .await;
        drop(ws);

        // ...and the next one is complete.
        let (mut ws, _) = accept_on(&listener, "t3", true).await;
        serve_contract(&mut ws).await;
        let _ = ws.next().await;
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    until(&c, |s| {
        matches!(s, ConnectionState::Connected { generation: 2, .. })
    })
    .await;
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn persistent_api_error_during_verification_ends_the_client() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);

        // One attempt plus three tolerated retries, each refused with the same API error.
        for _ in 0..4 {
            let (mut ws, _) = accept_on(&listener, "t2", true).await;
            let request = recv(&mut ws).await;
            send(
                &mut ws,
                json!({"type":"response","id":request["id"],"seq":0,"error":{"code":"forbidden","status":403,"message":"no access"}}),
            )
            .await;
            let _ = ws.next().await; // the client's goodbye
        }

        // A further retry would arrive here and make this assertion fail.
        assert!(
            tokio::time::timeout(Duration::from_millis(300), listener.accept())
                .await
                .is_err()
        );
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    let ConnectionState::Closed(reason) =
        until(&c, |s| matches!(s, ConnectionState::Closed(_))).await
    else {
        unreachable!()
    };
    assert!(
        reason.contains("reconnect refused") && reason.contains("forbidden"),
        "{reason}"
    );
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn welcome_without_a_token_keeps_the_one_we_hold() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);

        let (mut ws, _) = accept_on(&listener, "", true).await;
        serve_contract(&mut ws).await;
        drop(ws);

        let (mut ws, hello) = accept_on(&listener, "", true).await;
        assert_eq!(hello["reconnect_token"], "t1");
        serve_contract(&mut ws).await;
        let _ = ws.next().await;
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    until(&c, |s| {
        matches!(s, ConnectionState::Connected { generation: 3, .. })
    })
    .await;
    assert_eq!(c.reconnect_token(), Some(ReconnectToken::new("t1")));
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn malformed_response_tells_the_caller_the_outcome_is_unknown() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        let request = recv(&mut ws).await;
        // A response with no payload is malformed.
        send(
            &mut ws,
            json!({"type":"response","id":request["id"],"seq":0}),
        )
        .await;
        let (mut ws, _) = accept_on(&listener, "t2", true).await;
        serve_contract(&mut ws).await;
        let _ = ws.next().await;
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    let error = c.call_unchecked_raw("x", json!({})).await.unwrap_err();
    assert!(matches!(error, Error::ConnectionLost(_)), "{error:?}");
    until(&c, |s| {
        matches!(s, ConnectionState::Connected { generation: 2, .. })
    })
    .await;
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn zero_delays_are_corrected_and_the_loop_is_still_bounded() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        for _ in 0..4 {
            let (mut ws, _) = accept_on(&listener, "t", false).await;
            serve_contract(&mut ws).await;
            drop(ws);
        }
    });
    let policy = ReconnectPolicy::default()
        .with_initial_delay(Duration::ZERO)
        .with_max_delay(Duration::ZERO)
        .with_max_attempts(Some(3));
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), policy)
        .await
        .unwrap();
    let ConnectionState::Closed(reason) =
        until(&c, |s| matches!(s, ConnectionState::Closed(_))).await
    else {
        unreachable!()
    };
    assert!(
        reason.contains("gave up reconnecting after 3 attempts"),
        "{reason}"
    );
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn silent_link_is_detected_by_keepalive_and_reconnected() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut first, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut first).await;
        // Stay connected but never read again, so pings are never answered: a half-open link.
        let (mut second, hello) = accept_on(&listener, "t2", true).await;
        assert_eq!(hello["reconnect_token"], "t1");
        serve_contract(&mut second).await;
        let _ = second.next().await;
        drop(first);
    });
    let policy = quick_policy(None).with_keepalive(Some(Duration::from_millis(30)));
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), policy)
        .await
        .unwrap();
    until(&c, |s| {
        matches!(s, ConnectionState::Connected { generation: 2, .. })
    })
    .await;
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn failure_while_connecting_is_the_real_error_not_a_reconnect_refusal() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        let _ = recv(&mut ws).await;
        drop(ws);
    });
    let error = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .err()
        .expect("initial verification dropped");
    // The real cause (the connection dropped), not a refusal from the reconnect machinery.
    assert!(
        matches!(error, Error::Transport(_) | Error::Closed(_)),
        "{error:?}"
    );
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn token_is_not_reported_until_its_connection_is_accepted() {
    let (listener, path) = listener();
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
    let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);

        // Issues t2, then fails before verification completes.
        let (mut ws, _) = accept_on(&listener, "t2", true).await;
        let _ = recv(&mut ws).await;
        drop(ws);
        dropped_tx.send(()).unwrap();
        go_rx.await.unwrap();

        let (mut ws, hello) = accept_on(&listener, "t3", true).await;
        assert_eq!(hello["reconnect_token"], "t2");
        serve_contract(&mut ws).await;
        let _ = ws.next().await;
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    dropped_rx.await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    // t2 belongs to a connection that was never accepted, so it is not what we report.
    assert_eq!(c.reconnect_token(), Some(ReconnectToken::new("t1")));
    go_tx.send(()).unwrap();
    until(&c, |s| {
        matches!(s, ConnectionState::Connected { generation: 2, .. })
    })
    .await;
    assert_eq!(c.reconnect_token(), Some(ReconnectToken::new("t3")));
    c.close().await.unwrap();
    server.await.unwrap();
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

#[tokio::test]
async fn enormous_durations_do_not_crash_the_connection_task() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t", false).await;
        serve_contract(&mut ws).await;
        let _ = ws.next().await;
    });
    let policy = ReconnectPolicy::default()
        .with_initial_delay(Duration::MAX)
        .with_max_delay(Duration::MAX)
        .with_keepalive(Some(Duration::MAX));
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), policy)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        c.connection_state(),
        ConnectionState::Connected {
            generation: 1,
            resumed: false
        }
    );
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn resumed_connection_may_continue_event_numbering() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);

        // Resumed: the server carries on from where it was instead of restarting at 1.
        let (mut ws, _) = accept_on(&listener, "t2", true).await;
        serve_contract(&mut ws).await;
        for seq in [41, 42] {
            send(
                &mut ws,
                json!({"type":"event","seq":seq,"payload":{"type":"n","payload":{}}}),
            )
            .await;
        }
        let _ = ws.next().await;
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    let mut events = c.subscribe();
    let first = events.recv().await.unwrap();
    let second = events.recv().await.unwrap();
    assert_eq!(
        (first.generation, first.seq, second.seq),
        (2, 41, 42),
        "contiguity is still required after the baseline"
    );
    assert_eq!(
        c.connection_state(),
        ConnectionState::Connected {
            generation: 2,
            resumed: true
        }
    );
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn fresh_connection_must_still_start_at_one() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);

        // Not resumed, so numbering must restart at 1; 5 is a gap and costs the connection.
        let (mut ws, _) = accept_on(&listener, "t2", false).await;
        serve_contract(&mut ws).await;
        send(
            &mut ws,
            json!({"type":"event","seq":5,"payload":{"type":"n","payload":{}}}),
        )
        .await;
        let _ = ws.next().await;
        drop(ws);

        let (mut ws, _) = accept_on(&listener, "t3", false).await;
        serve_contract(&mut ws).await;
        let _ = ws.next().await;
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    until(&c, |s| {
        matches!(s, ConnectionState::Connected { generation: 3, .. })
    })
    .await;
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn failed_verification_says_goodbye_before_dropping() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        let request = recv(&mut ws).await;
        send(
            &mut ws,
            json!({"type":"response","id":request["id"],"seq":0,"error":{"code":"forbidden","status":403,"message":"no"}}),
        )
        .await;
        matches!(ws.next().await, Some(Ok(Message::Close(_))))
    });
    let error = Client::connect(Endpoint::Unix(path.clone()))
        .await
        .err()
        .expect("verification refused");
    assert!(matches!(error, Error::Api { status: 403, .. }), "{error:?}");
    assert!(server.await.unwrap(), "server never saw a Close frame");
    let _ = std::fs::remove_file(path);
}

// Answers a connection attempt with a bare HTTP status instead of a WebSocket upgrade.
async fn refuse_upgrade(listener: &UnixListener, status_line: &str) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut buf = [0u8; 4096];
    let _ = stream.read(&mut buf).await.unwrap();
    let response =
        format!("HTTP/1.1 {status_line}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    stream.write_all(response.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn persistent_upgrade_refusal_ends_the_client() {
    // 403 every time: the server really does say no, so the client stops after a few tries.
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);
        // One attempt plus three tolerated retries.
        for _ in 0..4 {
            refuse_upgrade(&listener, "403 Forbidden").await;
        }

        // A further retry would arrive here and make this assertion fail.
        assert!(
            tokio::time::timeout(Duration::from_millis(300), listener.accept())
                .await
                .is_err()
        );
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    let ConnectionState::Closed(reason) =
        until(&c, |s| matches!(s, ConnectionState::Closed(_))).await
    else {
        unreachable!()
    };
    assert!(
        reason.contains("reconnect refused") && reason.contains("403"),
        "{reason}"
    );
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn a_transient_refusal_during_a_restart_is_survived() {
    // A gateway answers 403 while it finds its backend, then lets us through.
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);
        refuse_upgrade(&listener, "403 Forbidden").await;
        let (mut ws, _) = accept_on(&listener, "t2", true).await;
        serve_contract(&mut ws).await;
        let _ = ws.next().await;
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    until(&c, |s| {
        matches!(s, ConnectionState::Connected { generation: 2, .. })
    })
    .await;
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn gateway_error_on_upgrade_is_retried() {
    // 503: a proxy whose backend is restarting. That is transient and is retried.
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);
        refuse_upgrade(&listener, "503 Service Unavailable").await;
        let (mut ws, _) = accept_on(&listener, "t2", true).await;
        serve_contract(&mut ws).await;
        let _ = ws.next().await;
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    until(&c, |s| {
        matches!(s, ConnectionState::Connected { generation: 2, .. })
    })
    .await;
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn keepalive_pings_only_a_quiet_link() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        let mut pings_while_busy = 0;
        // Busy phase: an event every 10 ms for 600 ms, longer than the 400 ms keepalive. The
        // probe threshold is 200 ms, so only a stall of that size on a loaded machine could
        // legitimately trigger one.
        for seq in 1..=60 {
            send(
                &mut ws,
                json!({"type":"event","seq":seq,"payload":{"type":"n","payload":{}}}),
            )
            .await;
            let tick = tokio::time::sleep(Duration::from_millis(10));
            tokio::pin!(tick);
            loop {
                tokio::select! {
                    frame = ws.next() => {
                        if matches!(frame, Some(Ok(Message::Ping(_)))) {
                            pings_while_busy += 1;
                        }
                    }
                    _ = &mut tick => break,
                }
            }
        }

        // Quiet phase: now a probe must arrive.
        let quiet = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(ws.next().await, Some(Ok(Message::Ping(_)))) {
                    return true;
                }
            }
        })
        .await
        .unwrap_or(false);
        (pings_while_busy, quiet)
    });
    let policy = quick_policy(None).with_keepalive(Some(Duration::from_millis(400)));
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), policy)
        .await
        .unwrap();
    let (pings_while_busy, quiet) = server.await.unwrap();
    assert_eq!(
        pings_while_busy, 0,
        "pinged a link that was carrying traffic"
    );
    assert!(quiet, "never probed a quiet link");
    c.close().await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn a_connection_that_stays_up_long_enough_resets_the_attempt_budget() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);

        // Second connection lives past `stable_after`, then drops...
        let (mut ws, _) = accept_on(&listener, "t2", true).await;
        serve_contract(&mut ws).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        drop(ws);

        // ...and with a budget of one attempt, a third connection is only possible if it reset.
        let (mut ws, _) = accept_on(&listener, "t3", true).await;
        serve_contract(&mut ws).await;
        let _ = ws.next().await;
    });
    let policy = quick_policy(Some(1)).with_stable_after(Duration::from_secs(1));
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), policy)
        .await
        .unwrap();
    until(&c, |s| {
        matches!(s, ConnectionState::Connected { generation: 3, .. })
    })
    .await;
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn refused_welcome_says_goodbye_before_dropping() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_hello(&listener).await;
        send(&mut ws, json!({"type":"welcome","protocol":"rex.control.v1","api_revision":api::API_REVISION + 1,"limits":{"max_message_bytes":1048576}})).await;
        matches!(ws.next().await, Some(Ok(Message::Close(_))))
    });
    let error = Client::connect(Endpoint::Unix(path.clone()))
        .await
        .err()
        .expect("incompatible welcome");
    assert!(matches!(error, Error::Protocol(_)), "{error:?}");
    assert!(server.await.unwrap(), "server never saw a Close frame");
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn close_returns_only_after_the_state_says_closed() {
    for _ in 0..20 {
        let (listener, path) = listener();
        let server = tokio::spawn(async move {
            let (mut ws, _) = accept_on(&listener, "t", false).await;
            serve_contract(&mut ws).await;
            let _ = ws.next().await;
        });
        let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
            .await
            .unwrap();
        c.close().await.unwrap();
        assert_eq!(
            c.connection_state(),
            ConnectionState::Closed("client closed".into())
        );
        server.await.unwrap();
        let _ = std::fs::remove_file(path);
    }
}

#[tokio::test]
async fn non_json_frame_while_verifying_is_survived() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);

        // A gateway in mid-restart sends something that is not JSON.
        let (mut ws, _) = accept_on(&listener, "t2", true).await;
        let _ = recv_raw(&mut ws).await;
        ws.send(Message::text("<html>bad gateway</html>"))
            .await
            .unwrap();
        let _ = ws.next().await;
        drop(ws);

        let (mut ws, _) = accept_on(&listener, "t3", true).await;
        serve_contract(&mut ws).await;
        let _ = ws.next().await;
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    until(&c, |s| {
        matches!(s, ConnectionState::Connected { generation: 2, .. })
    })
    .await;
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

// The next frame, undecoded.
async fn recv_raw(ws: &mut WebSocketStream<UnixStream>) -> String {
    ws.next()
        .await
        .unwrap()
        .unwrap()
        .to_text()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn refusals_are_tolerated_for_the_grace_period_not_just_a_count() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);
        // A gateway that keeps saying 403, far more often than three times.
        loop {
            refuse_upgrade(&listener, "403 Forbidden").await;
        }
    });
    let policy = quick_policy(None).with_refusal_grace(Duration::from_millis(600));
    let started = Instant::now();
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), policy)
        .await
        .unwrap();
    // With the count alone the client would be gone within ~100 ms; the grace keeps it alive.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !matches!(c.connection_state(), ConnectionState::Closed(_)),
        "gave up before the grace period: {:?}",
        c.connection_state()
    );
    let ConnectionState::Closed(reason) =
        until(&c, |s| matches!(s, ConnectionState::Closed(_))).await
    else {
        unreachable!()
    };
    assert!(
        started.elapsed() >= Duration::from_millis(600),
        "{:?}",
        started.elapsed()
    );
    assert!(reason.contains("reconnect refused"), "{reason}");
    server.abort();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn a_flood_of_large_events_while_verifying_is_bounded_by_size() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);

        // Nine ~1 MB events before the first verification reply: past the 8 MiB budget.
        let (mut ws, _) = accept_on(&listener, "t2", true).await;
        let _ = recv(&mut ws).await;
        let padding = "x".repeat(1_000_000);
        for seq in 1..=9 {
            send(
                &mut ws,
                json!({"type":"event","seq":seq,"payload":{"type":"n","payload":{"pad":padding}}}),
            )
            .await;
        }
        let _ = ws.next().await;
        drop(ws);

        let (mut ws, _) = accept_on(&listener, "t3", true).await;
        serve_contract(&mut ws).await;
        let _ = ws.next().await;
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    // The flooded connection is abandoned and retried, not buffered without limit, and not fatal.
    until(&c, |s| {
        matches!(s, ConnectionState::Connected { generation: 2, .. })
    })
    .await;
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn the_connection_watch_never_exposes_a_guard_and_ends_cleanly() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t", false).await;
        serve_contract(&mut ws).await;
        let _ = ws.next().await;
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    let mut watch = c.watch_connection();
    assert_eq!(
        watch.current(),
        ConnectionState::Connected {
            generation: 1,
            resumed: false
        }
    );
    c.close().await.unwrap();
    // First the final state arrives, then the channel ends.
    watch.changed().await.unwrap();
    assert!(matches!(watch.current(), ConnectionState::Closed(_)));
    assert!(watch.changed().await.is_err());
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[test]
fn events_can_be_built_for_tests_of_your_own_handlers() {
    let event = rex_native_client::Event::new(7, 2, json!({"type":"x"}));
    assert_eq!((event.seq, event.generation), (7, 2));
}

#[tokio::test]
async fn a_sequence_number_at_the_limit_is_a_protocol_error_not_a_crash() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        drop(ws);

        // Resumed connections may start anywhere, so this is accepted as a baseline...
        let (mut ws, _) = accept_on(&listener, "t2", true).await;
        serve_contract(&mut ws).await;
        for seq in [u64::MAX, 1] {
            // ...but the number after u64::MAX cannot exist.
            send(
                &mut ws,
                json!({"type":"event","seq":seq,"payload":{"type":"n","payload":{}}}),
            )
            .await;
        }
        let _ = ws.next().await;
        drop(ws);

        let (mut ws, _) = accept_on(&listener, "t3", true).await;
        serve_contract(&mut ws).await;
        let _ = ws.next().await;
    });
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), quick_policy(None))
        .await
        .unwrap();
    until(&c, |s| {
        matches!(s, ConnectionState::Connected { generation: 3, .. })
    })
    .await;
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn a_slow_but_moving_write_is_not_mistaken_for_a_dead_link() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let (mut ws, _) = accept_on(&listener, "t1", false).await;
        serve_contract(&mut ws).await;
        // Take the large request slowly: not reading for a while fills the buffers and stalls
        // the client's write, then draining it lets the write finish.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let request = recv(&mut ws).await;
        send(
            &mut ws,
            json!({"type":"response","id":request["id"],"seq":0,"payload":{"ok":true}}),
        )
        .await;
        let _ = ws.next().await;
    });
    // A 30 ms keepalive makes the base write limit 90 ms: the write below stalls for far longer,
    // yet it must complete rather than tear the connection down.
    let policy = quick_policy(None).with_keepalive(Some(Duration::from_millis(30)));
    let c = Client::connect_reconnecting(Endpoint::Unix(path.clone()), policy)
        .await
        .unwrap();
    let big = json!({"data": "x".repeat(900_000)});
    let reply = c.call_unchecked_raw("big", big).await.unwrap();
    assert_eq!(reply.value["ok"], true);
    assert_eq!(
        reply.generation, 1,
        "the connection was needlessly replaced"
    );
    assert_eq!(
        c.connection_state(),
        ConnectionState::Connected {
            generation: 1,
            resumed: false
        }
    );
    c.close().await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(path);
}
