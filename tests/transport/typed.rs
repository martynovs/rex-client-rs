use super::*;
use rex_native_client::{Event, Field, Method};

struct RawVersionRequest;

impl Method for RawVersionRequest {
    type Request = Value;

    type Response = api::ServerVersionResponse;

    const NAME: &'static str = "server.version";
}

#[tokio::test]
async fn typed_call_checks_both_contracts_and_preserves_reply_sequence() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let mut ws = accept(listener).await;
        let snapshot: Value = serde_json::from_str(rex_native_client::SNAPSHOT).unwrap();
        for (seq, version) in [(7, snapshot["version"].clone()), (8, json!({}))] {
            let request = recv(&mut ws).await;
            assert_eq!(request["method"], "server.version");
            assert_eq!(request["payload"], json!({}));
            send(
                &mut ws,
                json!({"type":"response", "id":request["id"], "seq":seq, "payload":version}),
            )
            .await;
        }
        assert!(matches!(ws.next().await, Some(Ok(Message::Close(_)))));
    });
    let client = Client::connect_for_capture(Endpoint::Unix(path.clone()), None)
        .await
        .unwrap();
    let invalid = client
        .call_with_seq::<RawVersionRequest>(&json!({"extra": true}))
        .await;
    assert!(
        matches!(invalid, Err(Error::Schema(message)) if message.contains("server.version request:"))
    );
    let reply = client
        .call_with_seq::<api::methods::ServerVersion>(&api::ServerVersionRequest::new())
        .await
        .unwrap();
    assert_eq!((reply.seq, reply.generation), (7, 1));
    assert_eq!(
        reply.value.api_revision,
        Field::Present(u64::from(api::API_REVISION))
    );
    let invalid = client.server_version().await;
    assert!(
        matches!(invalid, Err(Error::Schema(message)) if message.contains("server.version response:"))
    );
    client.close().await.unwrap();
    server.await.unwrap();
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn typed_block_event_distinguishes_unrelated_and_invalid_payloads() {
    let (listener, path) = listener();
    let server = tokio::spawn(async move {
        let mut ws = accept(listener).await;
        assert!(matches!(ws.next().await, Some(Ok(Message::Close(_)))));
    });
    let client = Client::connect_for_capture(Endpoint::Unix(path.clone()), None)
        .await
        .unwrap();
    let mut payload = json!({"type":"session_event","payload":{"event":{
        "type":"block_event","payload":{"creator_name":"com.superlogical.terminal","name":"bell","payload":{}}
    }}});
    let decode = |payload| {
        client.decode_block_event::<api::block_events::RexBell>(&Event::new(1, 1, payload))
    };
    assert_eq!(
        decode(payload.clone()).unwrap(),
        Some(api::RexBellPayload::new())
    );
    payload["payload"]["event"]["payload"]["payload"] = json!({"extra": true});
    assert!(matches!(decode(payload.clone()), Err(Error::Schema(_))));
    payload["payload"]["event"]["payload"]["name"] = json!("unrelated");
    assert_eq!(decode(payload).unwrap(), None);
    assert_eq!(decode(json!({"type":"server_event"})).unwrap(), None);
    client.close().await.unwrap();
    server.await.unwrap();
    std::fs::remove_file(path).unwrap();
}
