use crate::{Error, Result};
use futures_util::{Sink, Stream};
use std::{path::PathBuf, pin::Pin};
use tokio::net::UnixStream;
use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};

pub(super) fn transport(e: impl std::fmt::Display) -> Error {
    Error::Transport(e.to_string())
}

/// A failed WebSocket upgrade. The server (or a proxy in front of it) answered, and a 4xx other
/// than "timeout" or "too many requests" means it said no: bad credentials, a missing route. That
/// will not change by asking again, so it is an API-level refusal, not a transport hiccup. 5xx
/// (a proxy whose backend is restarting) and everything below HTTP stay transient.
fn upgrade_error(error: tungstenite::Error) -> Error {
    if let tungstenite::Error::Http(response) = &error {
        let status = response.status();
        if status.is_client_error() && !matches!(status.as_u16(), 408 | 425 | 429) {
            return Error::Api {
                code: "upgrade_refused".into(),
                status: status.as_u16(),
                message: format!("the server refused the WebSocket upgrade: {status}"),
            };
        }
    }
    transport(error)
}

#[derive(Clone, Debug)]
pub enum Endpoint {
    Unix(PathBuf),
    Url(String),
}

impl Endpoint {
    pub fn local() -> Result<Self> {
        if let Ok(value) = std::env::var("REX_SERVER") {
            return Self::parse(&value);
        }
        let home = std::env::var_os("HOME").ok_or_else(|| {
            Error::Transport("HOME missing; configure endpoint explicitly".into())
        })?;
        #[cfg(target_os = "macos")]
        let path = PathBuf::from(home).join("Library/Application Support/rex/server.sock");
        #[cfg(not(target_os = "macos"))]
        let path = if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
            PathBuf::from(runtime).join("rex/server.sock")
        } else {
            return Err(Error::Transport(format!(
                "configure Unix socket explicitly; no XDG_RUNTIME_DIR (HOME={home:?})"
            )));
        };
        Ok(Self::Unix(path))
    }

    pub fn parse(value: &str) -> Result<Self> {
        if let Some(path) = value.strip_prefix("unix://") {
            return unix_url(path);
        }
        if value.starts_with('/') {
            return Ok(Self::Unix(value.into()));
        }
        if ["http://", "https://", "ws://", "wss://"]
            .iter()
            .any(|prefix| value.starts_with(prefix))
        {
            return network_url(value);
        }
        Err(Error::Transport("expected Unix path, unix:// URL, or http(s)/ws(s) URL; SSH/Tailscale identity transports not implemented".into()))
    }
}

fn unix_url(path: &str) -> Result<Endpoint> {
    // The URL parser decodes percent escapes without treating plus as a space.
    let url = reqwest::Url::parse(&format!("file://{path}")).map_err(transport)?;
    Ok(Endpoint::Unix(url.to_file_path().map_err(|_| {
        Error::Transport("invalid Unix socket URL".into())
    })?))
}

fn network_url(value: &str) -> Result<Endpoint> {
    let url = reqwest::Url::parse(value).map_err(transport)?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::Transport("credentials in URL not supported".into()));
    }
    Ok(Endpoint::Url(value.trim_end_matches('/').into()))
}

/// Point a network endpoint at a well-known Rex route without forwarding its query.
pub(super) fn service_url(
    base: &str,
    path: &str,
    clear: &str,
    secure: &str,
) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(base).map_err(transport)?;
    let scheme = if matches!(url.scheme(), "https" | "wss") {
        secure
    } else {
        clear
    };
    url.set_scheme(scheme)
        .map_err(|_| Error::Transport("invalid URL scheme".into()))?;
    url.set_path(path);
    url.set_query(None);
    Ok(url)
}

pub(super) trait WsIo:
    Stream<Item = std::result::Result<Message, tungstenite::Error>>
    + Sink<Message, Error = tungstenite::Error>
    + Send
    + Unpin
{
}

impl<T> WsIo for T where
    T: Stream<Item = std::result::Result<Message, tungstenite::Error>>
        + Sink<Message, Error = tungstenite::Error>
        + Send
        + Unpin
{
}

pub(super) type Socket = Pin<Box<dyn WsIo>>;

pub(super) const LOCAL_MESSAGE_LIMIT: usize = 1024 * 1024;

pub(super) async fn socket(endpoint: &Endpoint, path: &str, protocol: &str) -> Result<Socket> {
    let request = upgrade_request(endpoint, path, protocol)?;
    let config = tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(LOCAL_MESSAGE_LIMIT));
    let (ws, response): (Socket, _) = match endpoint {
        Endpoint::Unix(path) => {
            let stream = UnixStream::connect(path).await.map_err(transport)?;
            let (ws, response) =
                tokio_tungstenite::client_async_with_config(request, stream, Some(config))
                    .await
                    .map_err(upgrade_error)?;
            (Box::pin(ws), response)
        }
        Endpoint::Url(_) => {
            let (ws, response) =
                tokio_tungstenite::connect_async_with_config(request, Some(config), false)
                    .await
                    .map_err(upgrade_error)?;
            (Box::pin(ws), response)
        }
    };
    check_subprotocol(&response, protocol)?;
    Ok(ws)
}

fn upgrade_request(
    endpoint: &Endpoint,
    path: &str,
    protocol: &str,
) -> Result<tungstenite::handshake::client::Request> {
    let url = match endpoint {
        Endpoint::Unix(_) => format!("ws://localhost{path}"),
        Endpoint::Url(base) => service_url(base, path, "ws", "wss")?.to_string(),
    };
    let mut request = url.into_client_request().map_err(transport)?;
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        protocol.parse().map_err(transport)?,
    );
    Ok(request)
}

fn check_subprotocol(
    response: &tungstenite::handshake::client::Response,
    protocol: &str,
) -> Result<()> {
    if response
        .headers()
        .get("Sec-WebSocket-Protocol")
        .and_then(|v| v.to_str().ok())
        != Some(protocol)
    {
        return Err(Error::Protocol(
            "missing/wrong WebSocket subprotocol".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_decodes_unix() {
        match Endpoint::parse("unix:///tmp/a%20b.sock").unwrap() {
            Endpoint::Unix(p) => assert_eq!(p, PathBuf::from("/tmp/a b.sock")),
            _ => panic!(),
        }
    }

    #[test]
    fn network_routes_preserve_security_and_drop_the_base_path_and_query() {
        for (base, scheme) in [
            ("http", "ws"),
            ("ws", "ws"),
            ("https", "wss"),
            ("wss", "wss"),
        ] {
            let endpoint =
                Endpoint::parse(&format!("{base}://localhost:9000/ignored?x=1")).unwrap();
            let request = upgrade_request(&endpoint, "/api/control", "rex.control.v1").unwrap();
            assert_eq!(
                request.uri().to_string(),
                format!("{scheme}://localhost:9000/api/control")
            );
            assert_eq!(
                request.headers()["Sec-WebSocket-Protocol"],
                "rex.control.v1"
            );
        }
        assert!(Endpoint::parse("https://user:pass@localhost").is_err());
        assert!(Endpoint::parse("unix://remote/socket").is_err());
        assert!(Endpoint::parse("ssh://localhost").is_err());
    }

    #[tokio::test]
    async fn network_socket_negotiates_the_control_subprotocol() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{
            accept_hdr_async,
            tungstenite::handshake::server::{Request, Response},
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (io, _) = listener.accept().await.unwrap();
            #[allow(clippy::result_large_err)]
            let mut socket = accept_hdr_async(io, |request: &Request, mut response: Response| {
                assert_eq!(request.uri().path(), "/api/control");
                assert_eq!(
                    request.headers()["Sec-WebSocket-Protocol"],
                    "rex.control.v1"
                );
                response
                    .headers_mut()
                    .insert("Sec-WebSocket-Protocol", "rex.control.v1".parse().unwrap());
                Ok(response)
            })
            .await
            .unwrap();
            socket.send(Message::text("connected")).await.unwrap();
        });
        let endpoint = Endpoint::parse(&format!("http://{address}")).unwrap();
        let frame = socket(&endpoint, "/api/control", "rex.control.v1")
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frame.to_text().unwrap(), "connected");
        server.await.unwrap();
    }
}
