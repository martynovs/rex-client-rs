use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("json"));
    }
}

#[derive(Clone, Copy)]
enum Discovery {
    Consistent,
    ChangedHelp,
    ChangedVersion,
}

async fn capture_peer(listener: UnixListener, scenario: Discovery) {
    let mut snapshot: Value = serde_json::from_str(rex_native_client::SNAPSHOT).unwrap();
    let (stream, _) = listener.accept().await.unwrap();
    let mut http = BufReader::new(stream);
    let mut line = String::new();
    http.read_line(&mut line).await.unwrap();
    assert_eq!(line, "GET /api/help HTTP/1.1\r\n");
    loop {
        line.clear();
        assert_ne!(http.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
    }
    let body = snapshot["help"].to_string();
    http.get_mut().write_all(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
    ).as_bytes()).await.unwrap();
    drop(http);

    let (mut ws, _) = accept_on(&listener, "", false).await;
    snapshot["creators"]["creators"][0]["host_id"] = json!("local-runtime-host");
    let mut calls = vec![
        ("server.version", snapshot["version"].clone()),
        ("block_creator.list", snapshot["creators"].clone()),
    ];
    let mut help = snapshot["help"].clone();
    if matches!(scenario, Discovery::ChangedHelp) {
        help["methods"].as_array_mut().unwrap().pop().unwrap();
    }
    calls.push(("help.all", help));
    if !matches!(scenario, Discovery::ChangedHelp) {
        let mut version = snapshot["version"].clone();
        if matches!(scenario, Discovery::ChangedVersion) {
            version["commit"] = json!("restarted");
        }
        calls.push(("server.version", version));
    }
    for (method, payload) in calls {
        let request = recv(&mut ws).await;
        assert_eq!(request["method"], method);
        send(
            &mut ws,
            json!({"type":"response", "id":request["id"], "seq":0, "payload":payload}),
        )
        .await;
    }
    assert!(matches!(ws.next().await, Some(Ok(Message::Close(_)))));
}

#[tokio::test]
async fn cli_capture_writes_a_candidate_without_runtime_metadata() {
    let (listener, path) = listener();
    let _scratch = Scratch(path.clone());
    let server = tokio::spawn(capture_peer(listener, Discovery::Consistent));
    let out = path.with_extension("json");
    let output_path = out.clone();
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_rex-codegen"))
            .arg("capture")
            .arg("--socket")
            .arg(path)
            .arg("--out")
            .arg(output_path)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.await.unwrap();
    let candidate: Value = serde_json::from_slice(&std::fs::read(out).unwrap()).unwrap();
    let pinned: Value = serde_json::from_str(rex_native_client::SNAPSHOT).unwrap();
    assert_eq!(candidate, pinned);
}

#[tokio::test]
async fn capture_rejects_disagreement_and_closes_the_socket() {
    for (scenario, reason) in [
        (Discovery::ChangedHelp, "HTTP/control discovery disagrees"),
        (
            Discovery::ChangedVersion,
            "server version changed during capture",
        ),
    ] {
        let (listener, path) = listener();
        let _scratch = Scratch(path.clone());
        let server = tokio::spawn(capture_peer(listener, scenario));
        let result = rex_native_client::capture(Endpoint::Unix(path)).await;
        assert!(matches!(result, Err(Error::Schema(message)) if message.contains(reason)));
        server.await.unwrap();
    }
}
