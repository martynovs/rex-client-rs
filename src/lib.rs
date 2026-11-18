//! Typed native Rex client generated from a pinned live-server schema.
//!
//! Requests are constructed with generated Rust types, not JSON values:
//!
//! ```
//! use rex_native_client::api::SessionCreateRequest;
//!
//! let request = SessionCreateRequest::new().with_label("agent-run");
//! ```
//!
//! Incorrect field types fail to compile:
//!
//! ```compile_fail
//! use rex_native_client::api::SessionCreateRequest;
//!
//! let request = SessionCreateRequest::new().with_label(42);
//! ```
//!
//! Requests for another method also fail to compile:
//!
//! ```compile_fail
//! use rex_native_client::{Client, SessionId, api::SessionDestroyRequest};
//!
//! async fn wrong_request(client: &Client) {
//!     let id = SessionId::parse("session:test").unwrap();
//!     let wrong = SessionDestroyRequest::new(id);
//!     client.session_attach(&wrong).await.unwrap();
//! }
//! ```
//! Session IDs and block IDs cannot be swapped:
//!
//! ```compile_fail
//! use rex_native_client::{BlockId, api::SessionAttachRequest};
//!
//! let block = BlockId::parse("block:test").unwrap();
//! let request = SessionAttachRequest::new(block);
//! ```
//!
//! Unix UID/GID domains and unrelated kind enums cannot be swapped either:
//!
//! ```compile_fail
//! use rex_native_client::{Uid, PrincipalKind, api::ServerWhoamiResponsePrincipal};
//!
//! let principal = ServerWhoamiResponsePrincipal::new("uid 501", PrincipalKind::Peer, "unix")
//!     .with_gid(Uid::new(501));
//! ```
//!
//! ```compile_fail
//! use rex_native_client::{ClientKind, api::ServerWhoamiResponsePrincipal};
//!
//! let principal = ServerWhoamiResponsePrincipal::new("uid 501", ClientKind::Agent, "unix");
//! ```
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::UnixStream,
    sync::{broadcast, mpsc, oneshot},
};
use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};

mod ids;

mod kinds;

pub use ids::{BlockId, Gid, IdError, Pid, SessionId, Uid};
pub use kinds::{ActionKind, BlockedKind, ClientKind, LayerKind, PrincipalKind, TargetKind};

pub mod api {
    include!(concat!(env!("OUT_DIR"), "/api.rs"));
}

pub const MANIFEST: &str = include_str!(concat!(env!("OUT_DIR"), "/manifest.json"));

pub const SNAPSHOT: &str = include_str!("../schema/snapshot.json");

/// Preserves absent vs present-null on optional nullable schema properties.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum Field<T> {
    #[default]
    Missing,
    Present(T),
}

impl<T> Field<T> {
    pub fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }
}

impl<T: Serialize> Serialize for Field<T> {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Missing => Err(serde::ser::Error::custom(
                "Missing must be skipped as a struct field",
            )),
            Self::Present(v) => v.serialize(s),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Field<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        T::deserialize(d).map(Self::Present)
    }
}

pub fn required<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<T, D::Error> {
    T::deserialize(d)
}

/// Full signed/unsigned 64-bit JSON integer range, without lossy f64 conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Integer {
    Signed(i64),
    Unsigned(u64),
}

impl From<i64> for Integer {
    fn from(v: i64) -> Self {
        Self::Signed(v)
    }
}

impl From<i32> for Integer {
    fn from(v: i32) -> Self {
        Self::Signed(v.into())
    }
}

impl From<u32> for Integer {
    fn from(v: u32) -> Self {
        Self::Unsigned(v.into())
    }
}

impl From<u64> for Integer {
    fn from(v: u64) -> Self {
        Self::Unsigned(v)
    }
}

pub trait Method {
    type Request: Serialize + DeserializeOwned;

    type Response: Serialize + DeserializeOwned;

    const NAME: &'static str;
}

pub trait Flavor {
    type Options: Serialize + DeserializeOwned;

    const NAME: &'static str;
}

pub trait BlockEvent {
    type Payload: Serialize + DeserializeOwned;

    const CREATOR: &'static str;

    const NAME: &'static str;
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("transport: {0}")]
    Transport(String),

    #[error("protocol incompatibility: {0}")]
    Protocol(String),

    #[error("schema incompatibility: {0}")]
    Schema(String),

    #[error("API {code} ({status}): {message}")]
    Api {
        code: String,
        status: u16,
        message: String,
    },

    #[error("request timed out; outcome may be unknown; do not retry blindly")]
    Timeout,

    #[error("connection closed: {0}")]
    Closed(String),

    #[error("JSON: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

fn transport(e: impl std::fmt::Display) -> Error {
    Error::Transport(e.to_string())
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
            // URL parser correctly decodes percent-encoded Unix paths without + conversion.
            let url = reqwest::Url::parse(&format!("file://{path}")).map_err(transport)?;
            return Ok(Self::Unix(url.to_file_path().map_err(|_| {
                Error::Transport("invalid Unix socket URL".into())
            })?));
        }
        if value.starts_with('/') {
            return Ok(Self::Unix(value.into()));
        }
        if value.starts_with("http://")
            || value.starts_with("https://")
            || value.starts_with("ws://")
            || value.starts_with("wss://")
        {
            let url = reqwest::Url::parse(value).map_err(transport)?;
            if !url.username().is_empty() || url.password().is_some() {
                return Err(Error::Transport("credentials in URL not supported".into()));
            }
            return Ok(Self::Url(value.trim_end_matches('/').into()));
        }
        Err(Error::Transport("expected Unix path, unix:// URL, or http(s)/ws(s) URL; SSH/Tailscale identity transports not implemented".into()))
    }
}

trait WsIo:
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

type Socket = Pin<Box<dyn WsIo>>;

const LOCAL_MESSAGE_LIMIT: usize = 1024 * 1024;

async fn socket(endpoint: &Endpoint, path: &str, protocol: &str) -> Result<Socket> {
    let mut request = match endpoint {
        Endpoint::Unix(_) => format!("ws://localhost{path}")
            .into_client_request()
            .map_err(transport)?,
        Endpoint::Url(base) => {
            let mut url = reqwest::Url::parse(base).map_err(transport)?;
            let scheme = if matches!(url.scheme(), "https" | "wss") {
                "wss"
            } else {
                "ws"
            };
            url.set_scheme(scheme)
                .map_err(|_| Error::Transport("invalid URL scheme".into()))?;
            url.set_path(path);
            url.set_query(None);
            url.to_string().into_client_request().map_err(transport)?
        }
    };
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        protocol.parse().map_err(transport)?,
    );
    let config = tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(LOCAL_MESSAGE_LIMIT));
    match endpoint {
        Endpoint::Unix(path) => {
            let stream = UnixStream::connect(path).await.map_err(transport)?;
            let (ws, response) =
                tokio_tungstenite::client_async_with_config(request, stream, Some(config))
                    .await
                    .map_err(transport)?;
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
            Ok(Box::pin(ws))
        }
        Endpoint::Url(_) => {
            let (ws, response) =
                tokio_tungstenite::connect_async_with_config(request, Some(config), false)
                    .await
                    .map_err(transport)?;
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
            Ok(Box::pin(ws))
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub payload: Value,
}

#[derive(Debug)]
pub struct Reply<T> {
    pub seq: u64,
    pub value: T,
}

#[derive(Clone)]
struct Welcome {
    revision: u32,
    max_message_bytes: usize,
    client_id: Option<String>,
    reconnect_token: Option<String>,
    resumed: bool,
}

// No Debug: reconnect tokens must not leak through diagnostic formatting.
#[derive(Clone)]
pub struct Client {
    tx: mpsc::Sender<Command>,
    events: Arc<std::sync::Mutex<broadcast::Receiver<Event>>>,
    counter: Arc<AtomicU64>,
    welcome: Welcome,
    timeout: Duration,
    snapshot: Arc<rex_schema::Snapshot>,
    endpoint: Endpoint,
}

type Response = Result<Reply<Value>>;

enum Command {
    Call {
        id: String,
        method: String,
        payload: Value,
        reply: oneshot::Sender<Response>,
    },
    Close(oneshot::Sender<()>),
}

impl Client {
    /// Exact revision + exact schema fingerprint by default. No mutation calls during verification.
    pub async fn connect(endpoint: Endpoint) -> Result<Self> {
        let client = Self::connect_for_capture(endpoint, None).await?;
        if let Err(error) = client.verify_contract().await {
            let _ = client.close().await;
            return Err(error);
        }
        Ok(client)
    }

    /// Bootstrap for schema capture/reconnect. Does not verify the server's contract.
    /// Typed calls are still validated locally; use connect() for normal applications.
    pub async fn connect_for_capture(
        endpoint: Endpoint,
        reconnect_token: Option<&str>,
    ) -> Result<Self> {
        let mut ws = tokio::time::timeout(
            Duration::from_secs(10),
            socket(&endpoint, "/api/control", "rex.control.v1"),
        )
        .await
        .map_err(|_| Error::Timeout)??;
        let mut hello = json!({"type":"hello","api_revision":api::API_REVISION,"api_min_revision":api::API_REVISION,
            "client":{"kind":"agent","name":"rex-native-client","version":env!("CARGO_PKG_VERSION")}});
        if let Some(token) = reconnect_token {
            hello["reconnect_token"] = token.into();
        }
        let hello = serde_json::to_string(&hello)?;
        if hello.len() >= 512 {
            return Err(Error::Protocol("hello must be under 512 bytes".into()));
        }
        ws.send(Message::text(hello)).await.map_err(transport)?;
        let welcome = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match ws.next().await {
                    Some(Ok(Message::Text(s))) => {
                        break serde_json::from_str::<Value>(&s).map_err(Error::from);
                    }
                    Some(Ok(Message::Ping(p))) => {
                        ws.send(Message::Pong(p)).await.map_err(transport)?;
                    }
                    other => {
                        break Err(Error::Protocol(format!(
                            "expected welcome; received {other:?}"
                        )));
                    }
                }
            }
        })
        .await
        .map_err(|_| Error::Timeout)??;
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
            .ok_or_else(|| Error::Protocol("invalid welcome limits".into()))?
            as usize;
        let welcome = Welcome {
            revision: api::API_REVISION,
            max_message_bytes: max.min(LOCAL_MESSAGE_LIMIT),
            client_id: welcome
                .pointer("/client/id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            reconnect_token: welcome
                .pointer("/client/reconnect_token")
                .and_then(Value::as_str)
                .map(str::to_owned),
            resumed: welcome
                .pointer("/client/resumed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
        let (tx, rx) = mpsc::channel(128);
        let (events, events_rx) = broadcast::channel(1024);
        tokio::spawn(actor(ws, rx, events, welcome.max_message_bytes));
        let snapshot = serde_json::from_str(SNAPSHOT)?;
        Ok(Self {
            tx,
            events: Arc::new(std::sync::Mutex::new(events_rx)),
            counter: Arc::new(AtomicU64::new(1)),
            welcome,
            timeout: Duration::from_secs(15),
            snapshot: Arc::new(snapshot),
            endpoint,
        })
    }

    pub fn revision(&self) -> u32 {
        self.welcome.revision
    }

    pub fn client_id(&self) -> Option<&str> {
        self.welcome.client_id.as_deref()
    }

    pub fn reconnect_token(&self) -> Option<&str> {
        self.welcome.reconnect_token.as_deref()
    }

    pub fn resumed(&self) -> bool {
        self.welcome.resumed
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events
            .lock()
            .expect("event subscription lock poisoned")
            .resubscribe()
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub async fn call<M: Method>(&self, request: &M::Request) -> Result<M::Response> {
        Ok(self.call_with_seq::<M>(request).await?.value)
    }

    pub async fn call_with_seq<M: Method>(
        &self,
        request: &M::Request,
    ) -> Result<Reply<M::Response>> {
        let methods = self.snapshot.methods().map_err(Error::Schema)?;
        let contract = methods
            .get(M::NAME)
            .ok_or_else(|| Error::Schema(format!("unknown generated method {}", M::NAME)))?;
        let payload = serde_json::to_value(request)?;
        rex_schema::validate(&contract.input, &payload)
            .map_err(|e| Error::Schema(format!("{} request: {e}", M::NAME)))?;
        let reply = self.call_unchecked_raw(M::NAME, payload).await?;
        rex_schema::validate(&contract.output, &reply.value)
            .map_err(|e| Error::Schema(format!("{} response: {e}", M::NAME)))?;
        Ok(Reply {
            seq: reply.seq,
            value: serde_json::from_value(reply.value)?,
        })
    }

    /// Explicit escape hatch used for capture. Not silently used for generated calls.
    pub async fn call_unchecked_raw(&self, method: &str, payload: Value) -> Result<Reply<Value>> {
        let id = self.counter.fetch_add(1, Ordering::Relaxed).to_string();
        let (tx, rx) = oneshot::channel();
        tokio::time::timeout(self.timeout, async {
            self.tx
                .send(Command::Call {
                    id,
                    method: method.into(),
                    payload,
                    reply: tx,
                })
                .await
                .map_err(|_| Error::Closed("dispatcher ended".into()))?;
            rx.await
                .map_err(|_| Error::Closed("dispatcher ended".into()))?
        })
        .await
        .map_err(|_| Error::Timeout)?
    }

    pub async fn verify_contract(&self) -> Result<()> {
        let help = self.call_unchecked_raw("help.all", json!({})).await?.value;
        let creators = self
            .call_unchecked_raw("block_creator.list", json!({}))
            .await?
            .value;
        let version = self
            .call_unchecked_raw("server.version", json!({}))
            .await?
            .value;
        let live = rex_schema::Snapshot {
            format_version: 1,
            protocol: "rex.control.v1".into(),
            help,
            creators,
            version,
        };
        let live_generated = rex_schema::generate(&live).map_err(Error::Schema)?;
        if live.revision().map_err(Error::Schema)? != api::API_REVISION as u64
            || live_generated.manifest.fingerprint != api::SCHEMA_FINGERPRINT
        {
            return Err(Error::Schema(
                "live server differs from pinned schema; capture, check drift, review, and rebuild"
                    .into(),
            ));
        }
        Ok(())
    }

    pub fn validate_flavor<F: Flavor>(&self, options: &F::Options) -> Result<Value> {
        let schema = self
            .snapshot
            .contracts()
            .map_err(Error::Schema)?
            .remove(&format!("flavor/{}", F::NAME))
            .ok_or_else(|| Error::Schema("unknown flavor".into()))?;
        let value = serde_json::to_value(options)?;
        rex_schema::validate(&schema, &value).map_err(Error::Schema)?;
        Ok(value)
    }

    /// Decode a matching block event; nonmatching/server events return None.
    pub fn decode_block_event<E: BlockEvent>(&self, event: &Event) -> Result<Option<E::Payload>> {
        let Some(inner) = event
            .payload
            .pointer("/payload/event")
            .filter(|_| event.payload["type"] == "session_event")
        else {
            return Ok(None);
        };
        if inner["type"] != "block_event" {
            return Ok(None);
        };
        let p = &inner["payload"];
        if p["creator_name"] != E::CREATOR || p["name"] != E::NAME {
            return Ok(None);
        }
        let schema = self
            .snapshot
            .contracts()
            .map_err(Error::Schema)?
            .remove(&format!("event/{}/{}", E::CREATOR, E::NAME))
            .ok_or_else(|| Error::Schema("unknown event schema".into()))?;
        rex_schema::validate(&schema, &p["payload"]).map_err(Error::Schema)?;
        Ok(Some(serde_json::from_value(p["payload"].clone())?))
    }

    pub async fn close(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Command::Close(tx))
            .await
            .map_err(|_| Error::Closed("dispatcher ended".into()))?;
        tokio::time::timeout(self.timeout, rx)
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(|_| Error::Closed("dispatcher ended".into()))
    }
}

async fn actor(
    mut ws: Socket,
    mut commands: mpsc::Receiver<Command>,
    events: broadcast::Sender<Event>,
    max: usize,
) {
    let mut pending: HashMap<String, oneshot::Sender<Response>> = HashMap::new();
    let mut last_seq = 0;
    let result:Result<()>=async{
        loop{
            // Cancelled/timed-out callers don't accumulate pending entries forever.
            pending.retain(|_,tx|!tx.is_closed());
            tokio::select!{
                command=commands.recv()=>match command{
                    Some(Command::Call{id,method,payload,reply})=>{
                        if pending.len()>=128{let _=reply.send(Err(Error::Protocol("128 in-flight request limit".into())));continue;}
                        let request=serde_json::to_string(&json!({"type":"request","id":id,"method":method,"payload":payload}))?;
                        if request.len()>max{let _=reply.send(Err(Error::Protocol("request exceeds message limit".into())));continue;}
                        pending.insert(id,reply);ws.send(Message::text(request)).await.map_err(transport)?;
                    }
                    Some(Command::Close(reply))=>{let _=ws.send(Message::Close(None)).await;let _=reply.send(());return Ok(());}
                    None=>{let _=ws.send(Message::Close(None)).await;return Ok(());}
                },
                frame=ws.next()=>match frame{
                    Some(Ok(Message::Text(text)))=>{
                        let message:Value=serde_json::from_str(&text)?;
                        match message.get("type").and_then(Value::as_str){
                            Some("response")=>{
                                let id=message["id"].as_str().ok_or_else(||Error::Protocol("response id not string".into()))?;
                                if let Some(reply)=pending.remove(id){
                                    let seq=message["seq"].as_u64().ok_or_else(||Error::Protocol("response seq missing".into()))?;
                                    let value=if let Some(e)=message.get("error").filter(|e|!e.is_null()){
                                        Err(Error::Api{code:e["code"].as_str().ok_or_else(||Error::Protocol("invalid error code".into()))?.into(),status:e["status"].as_u64().and_then(|n|u16::try_from(n).ok()).ok_or_else(||Error::Protocol("invalid error status".into()))?,message:e["message"].as_str().ok_or_else(||Error::Protocol("invalid error message".into()))?.into()})
                                    }else{Ok(Reply{seq,value:message.get("payload").cloned().ok_or_else(||Error::Protocol("response payload missing".into()))?})};
                                    let _=reply.send(value);
                                }
                            }
                            Some("event")=>{
                                let seq=message["seq"].as_u64().ok_or_else(||Error::Protocol("event seq missing".into()))?;
                                if seq!=last_seq+1{return Err(Error::Protocol(format!("event sequence gap: {last_seq} -> {seq}")));}last_seq=seq;
                                let payload=message.get("payload").cloned().ok_or_else(||Error::Protocol("event payload missing".into()))?;
                                let _=events.send(Event{seq,payload});
                            }
                            Some(_)=>{},None=>return Err(Error::Protocol("message type missing".into())),
                        }
                    }
                    Some(Ok(Message::Ping(p)))=>ws.send(Message::Pong(p)).await.map_err(transport)?,
                    Some(Ok(Message::Pong(_)))=>{},
                    Some(Ok(Message::Close(c)))=>return Err(Error::Closed(format!("{c:?}"))),
                    None=>return Err(Error::Closed("EOF".into())),
                    Some(Err(e))=>return Err(transport(e)),
                    _=>return Err(Error::Protocol("binary/unsupported control frame".into())),
                }
            }
        }
    }.await;
    let message = match result {
        Ok(()) => "client closed".into(),
        Err(e) => e.to_string(),
    };
    for (_, reply) in pending {
        let _ = reply.send(Err(Error::Closed(message.clone())));
    }
}

fn redact_creator_runtime_metadata(creators: &mut Value) -> Result<()> {
    let entries = creators
        .get_mut("creators")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| Error::Schema("creator discovery has no creators array".into()))?;
    for creator in entries {
        let object = creator
            .as_object_mut()
            .ok_or_else(|| Error::Schema("creator discovery entry is not an object".into()))?;
        object.remove("host_id");
    }
    Ok(())
}

/// Capture live HTTP schemas and server metadata. No shell/CLI execution.
/// Omits runtime creator host IDs from the persisted snapshot.
/// Uses the compiled wire revision for bootstrap; capture fails if it is no longer supported.
pub async fn capture(endpoint: Endpoint) -> Result<rex_schema::Snapshot> {
    let builder = reqwest::Client::builder().timeout(Duration::from_secs(15));
    let (http, url) = match &endpoint {
        Endpoint::Unix(path) => (
            builder
                .unix_socket(path.clone())
                .build()
                .map_err(transport)?,
            "http://localhost/api/help".into(),
        ),
        Endpoint::Url(base) => {
            let mut url = reqwest::Url::parse(base).map_err(transport)?;
            let scheme = if matches!(url.scheme(), "wss" | "https") {
                "https"
            } else {
                "http"
            };
            url.set_scheme(scheme)
                .map_err(|_| Error::Transport("invalid scheme".into()))?;
            url.set_path("/api/help");
            url.set_query(None);
            (builder.build().map_err(transport)?, url.to_string())
        }
    };
    let help: Value = http
        .get(url)
        .send()
        .await
        .map_err(transport)?
        .error_for_status()
        .map_err(transport)?
        .json()
        .await
        .map_err(transport)?;
    let client = Client::connect_for_capture(endpoint, None).await?;
    let result: Result<rex_schema::Snapshot> = async {
        let version = client
            .call_unchecked_raw("server.version", json!({}))
            .await?
            .value;
        let mut creators = client
            .call_unchecked_raw("block_creator.list", json!({}))
            .await?
            .value;
        redact_creator_runtime_metadata(&mut creators)?;
        let snapshot = rex_schema::Snapshot {
            format_version: 1,
            protocol: "rex.control.v1".into(),
            version,
            help,
            creators,
        };
        rex_schema::generate(&snapshot).map_err(Error::Schema)?;
        // Detect a restart/plugin/schema change between HTTP and control discovery.
        let native_help = client.call_unchecked_raw("help.all", json!({})).await?.value;
        let native = rex_schema::Snapshot { help: native_help, ..snapshot.clone() };
        if native.fingerprint().map_err(Error::Schema)? != snapshot.fingerprint().map_err(Error::Schema)? {
            return Err(Error::Schema("HTTP/control discovery disagrees; server may have changed during capture; retry capture".into()));
        }
        let after = client.call_unchecked_raw("server.version", json!({})).await?.value;
        if after != snapshot.version {
            return Err(Error::Schema("server version changed during capture; retry capture".into()));
        }
        Ok(snapshot)
    }
    .await;
    let closed = client.close().await;
    let snapshot = result?;
    closed?;
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Serialize, Deserialize)]
    struct Tri {
        #[serde(default, skip_serializing_if = "Field::is_missing")]
        v: Field<Option<String>>,
    }

    #[test]
    fn missing_null_value() {
        let missing: Tri = serde_json::from_value(json!({})).unwrap();
        let null: Tri = serde_json::from_value(json!({"v":null})).unwrap();
        assert_eq!(missing.v, Field::Missing);
        assert_eq!(null.v, Field::Present(None));
        assert_eq!(serde_json::to_value(missing).unwrap(), json!({}));
        assert_eq!(serde_json::to_value(null).unwrap(), json!({"v":null}));
    }

    #[test]
    fn snapshot_generates() {
        let s: rex_schema::Snapshot = serde_json::from_str(SNAPSHOT).unwrap();
        let g = rex_schema::generate(&s).unwrap();
        assert_eq!(g.manifest.api_revision, api::API_REVISION as u64);
        assert_eq!(g.manifest.fingerprint, api::SCHEMA_FINGERPRINT);
    }

    #[test]
    fn nullable_required_is_required() {
        let s: api::ComSuperlogicalTerminalProcessResponse =
            serde_json::from_value(json!({"last_exit":null})).unwrap();
        assert!(s.last_exit.is_none());
        assert!(
            serde_json::from_value::<api::ComSuperlogicalTerminalProcessResponse>(json!({}))
                .is_err()
        );
    }

    #[test]
    fn integers_preserve_full_64bit_range() {
        for value in [json!(i64::MIN), json!(u64::MAX)] {
            let typed: Integer = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(typed).unwrap(), value);
        }
    }

    #[test]
    fn capture_redaction_removes_only_runtime_identity() {
        let mut creators = json!({"creators":[{
            "name":"test", "host_id":"local-machine-identity",
            "api":{"methods":{"info":{"output_schema":{"properties":{"host_id":{"type":"string"}}}}}}
        }]});
        redact_creator_runtime_metadata(&mut creators).unwrap();
        assert!(creators["creators"][0].get("host_id").is_none());
        assert_eq!(
            creators.pointer("/creators/0/api/methods/info/output_schema/properties/host_id/type"),
            Some(&json!("string"))
        );
    }

    #[test]
    fn url_decodes_unix() {
        match Endpoint::parse("unix:///tmp/a%20b.sock").unwrap() {
            Endpoint::Unix(p) => assert_eq!(p, PathBuf::from("/tmp/a b.sock")),
            _ => panic!(),
        }
    }
}
