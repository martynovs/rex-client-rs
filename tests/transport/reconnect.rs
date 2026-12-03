use super::*;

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
