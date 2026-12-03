use super::*;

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
