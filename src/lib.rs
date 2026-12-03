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
//! A client ID is not a session ID, and a reconnect token is not printable text:
//!
//! ```compile_fail
//! use rex_native_client::{ClientId, api::SessionAttachRequest};
//!
//! let client = ClientId::parse("client:test").unwrap();
//! let request = SessionAttachRequest::new(client);
//! ```
//!
//! ```compile_fail
//! use rex_native_client::ReconnectToken;
//!
//! println!("{}", ReconnectToken::new("secret"));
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
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    net::UnixStream,
    sync::{broadcast, mpsc, oneshot, watch},
};
use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};

mod ids;

mod kinds;

pub use ids::{BlockId, ClientId, Gid, IdError, Pid, ReconnectToken, SessionId, Uid};
pub use kinds::{
    ActionKind, BlockedKind, ClientKind, LayerKind, PrincipalKind, TargetKind, TerminalFormat,
};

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

/// The JSON literal `false`, distinct from a boolean that can also be `true`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "bool", into = "bool")]
pub struct False;

impl TryFrom<bool> for False {
    type Error = &'static str;

    fn try_from(value: bool) -> std::result::Result<Self, Self::Error> {
        if value {
            Err("expected false")
        } else {
            Ok(Self)
        }
    }
}

impl From<False> for bool {
    fn from(_: False) -> Self {
        false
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
#[non_exhaustive]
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

    /// The connection dropped while this request was in flight. The server may or may not have
    /// executed it; the client never retries it.
    #[error("connection lost with request in flight (outcome unknown): {0}")]
    ConnectionLost(String),

    /// The request was refused locally, without being sent, because the client is
    /// reconnecting. It is safe to retry once `Client::connection_state` reports `Connected`.
    #[error("client is reconnecting; request was not sent")]
    Reconnecting,

    #[error("JSON: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

fn transport(e: impl std::fmt::Display) -> Error {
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
                    .map_err(upgrade_error)?;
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
                    .map_err(upgrade_error)?;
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
#[non_exhaustive]
pub struct Event {
    /// Per-connection sequence number. It restarts at 1 on every reconnect; compare
    /// `(generation, seq)`, not `seq` alone, when ordering or de-duplicating.
    pub seq: u64,

    /// The connection this event arrived on, matching `ConnectionState::Connected { generation }`.
    /// Real generations start at 1; 0 means unknown (an event deserialised from data stored
    /// before this field existed).
    #[serde(default)]
    pub generation: u64,

    pub payload: Value,
}

impl Event {
    /// For tests and fakes: `Event` is `#[non_exhaustive]`, so it cannot be built with a struct
    /// literal outside this crate.
    pub fn new(seq: u64, generation: u64, payload: Value) -> Self {
        Self {
            seq,
            generation,
            payload,
        }
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub struct Reply<T> {
    /// Per-connection sequence number: the reply is a snapshot as of this point in that
    /// connection's event stream. It restarts at 1 on every reconnect, so compare
    /// `(generation, seq)` with an event's, not `seq` alone.
    pub seq: u64,

    /// The connection this reply came from; see [`Event::generation`]. Always 1 for a client
    /// that does not reconnect.
    pub generation: u64,

    pub value: T,
}

#[derive(Clone)]
struct Welcome {
    revision: u32,
    max_message_bytes: usize,
    client_id: Option<ClientId>,
    reconnect_token: Option<ReconnectToken>,
    resumed: bool,
}

/// How an opted-in client re-establishes a dropped control connection.
///
/// Delays double after each attempt, up to `max_delay`. The first attempt after a drop is
/// immediate. There is no jitter; this client talks to one server, not a fleet.
///
/// Out-of-range values are corrected rather than honoured, because a zero delay would turn a
/// flapping server into a tight loop: `initial_delay` is raised to at least 10 ms, and
/// `max_delay` to at least `initial_delay`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReconnectPolicy {
    pub initial_delay: Duration,
    pub max_delay: Duration,
    /// How many reconnect attempts to make before giving up and closing; `None` retries forever.
    ///
    /// Attempts are counted since the last connection that stayed up for `stable_after`. That
    /// includes attempts that succeeded: a server that accepts a connection and drops it again
    /// straight away uses up attempts just as a refusing one does.
    pub max_attempts: Option<u32>,

    /// How long a connection must stay up before its history of failures (the attempt count and
    /// the grown delay) is forgotten. Raised to at least [`ReconnectPolicy::MIN_STABLE`].
    pub stable_after: Duration,

    /// How long refusals (an API error, a 4xx answer to the upgrade, a schema that differs from
    /// the pinned one) are tolerated while reconnecting, because a restarting gateway or server
    /// can answer them briefly. Refusals end the client only after at least three tries *and*
    /// this much time since the first one.
    pub refusal_grace: Duration,

    /// How often to ping an otherwise silent server. The connection is declared lost when nothing
    /// at all (no pong, no message) arrives for three intervals. Without this, a link that dies
    /// without closing, such as a sleeping laptop or a dropped NAT or VPN path, is never noticed
    /// and the client never reconnects. `None` turns the probe off. Raised to at least 10 ms.
    pub keepalive: Option<Duration>,
}

impl ReconnectPolicy {
    pub fn with_initial_delay(mut self, delay: Duration) -> Self {
        self.initial_delay = delay;
        self
    }

    pub fn with_max_delay(mut self, delay: Duration) -> Self {
        self.max_delay = delay;
        self
    }

    pub fn with_max_attempts(mut self, attempts: Option<u32>) -> Self {
        self.max_attempts = attempts;
        self
    }

    pub fn with_keepalive(mut self, interval: Option<Duration>) -> Self {
        self.keepalive = interval;
        self
    }

    pub fn with_stable_after(mut self, duration: Duration) -> Self {
        self.stable_after = duration;
        self
    }

    pub fn with_refusal_grace(mut self, duration: Duration) -> Self {
        self.refusal_grace = duration;
        self
    }

    /// The shortest `stable_after` that is honoured.
    pub const MIN_STABLE: Duration = Duration::from_secs(1);

    const MIN_DELAY: Duration = Duration::from_millis(10);

    /// Upper bound for every duration here. Nothing sensible needs more, and capping keeps
    /// `Instant` arithmetic from overflowing on values such as `Duration::MAX`.
    const MAX_DURATION: Duration = Duration::from_secs(24 * 60 * 60);

    fn normalized(mut self) -> Self {
        self.initial_delay = self
            .initial_delay
            .clamp(Self::MIN_DELAY, Self::MAX_DURATION);
        self.max_delay = self.max_delay.clamp(self.initial_delay, Self::MAX_DURATION);
        self.keepalive = self
            .keepalive
            .map(|interval| interval.clamp(Self::MIN_DELAY, Self::MAX_DURATION));
        self.stable_after = self
            .stable_after
            .clamp(Self::MIN_STABLE, Self::MAX_DURATION);
        self.refusal_grace = self.refusal_grace.min(Self::MAX_DURATION);
        self
    }
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_millis(250),
            max_delay: Duration::from_secs(10),
            max_attempts: None,
            keepalive: Some(Duration::from_secs(20)),
            stable_after: Duration::from_secs(30),
            refusal_grace: Duration::from_secs(30),
        }
    }
}

/// Where the control connection is. Never carries the reconnect token.
///
/// `#[non_exhaustive]`: match with a wildcard arm, so a state added later is not a compile error.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectionState {
    /// Connected. `generation` starts at 1 and increases by one on every reconnect, so a changed
    /// generation tells you server-side state may need to be reconciled. `resumed` is the
    /// server's report that it recognised the reconnect token for this connection.
    Connected { generation: u64, resumed: bool },

    /// The connection dropped; `attempt` is the number of the attempt now under way.
    Reconnecting { attempt: u32 },

    /// Terminal: closed by the caller, dropped without a reconnect policy, or reconnecting gave up.
    Closed(String),
}

/// Follows [`ConnectionState`] changes; see [`Client::watch_connection`].
#[derive(Clone, Debug)]
pub struct ConnectionWatch(watch::Receiver<ConnectionState>);

impl ConnectionWatch {
    /// The current state. Marks it as seen, so the next [`ConnectionWatch::changed`] waits for a
    /// newer one.
    pub fn current(&mut self) -> ConnectionState {
        self.0.borrow_and_update().clone()
    }

    /// Waits until the state differs from what `current` last returned. Errors once the client
    /// has ended and no further change can come.
    pub async fn changed(&mut self) -> Result<()> {
        self.0
            .changed()
            .await
            .map_err(|_| Error::Closed("the connection state is final".into()))
    }

    /// Waits until `accept` is true for the state (checking the current one first).
    pub async fn wait_for(
        &mut self,
        mut accept: impl FnMut(&ConnectionState) -> bool,
    ) -> Result<ConnectionState> {
        let reached = self.0.wait_for(|state| accept(state)).await;
        reached
            .map(|state| state.clone())
            .map_err(|_| Error::Closed("the connection state is final".into()))
    }
}

// No Debug: it holds the live connection state, and a reconnect token is a secret. (The token
// type itself prints as a placeholder, so this is belt and braces rather than the only guard.)
#[derive(Clone)]
pub struct Client {
    tx: mpsc::Sender<Command>,
    events: Arc<Mutex<broadcast::Receiver<Event>>>,
    counter: Arc<AtomicU64>,
    welcome: Arc<Mutex<Welcome>>,
    state: watch::Receiver<ConnectionState>,
    timeout: Duration,
    endpoint: Endpoint,
}

/// The pinned schema, parsed once per process. Every typed call validates against it, so
/// rebuilding it per call would be wasted work on the hot path.
struct Pinned {
    methods: std::collections::BTreeMap<String, rex_schema::Method>,
    contracts: std::collections::BTreeMap<String, Value>,
}

fn pinned() -> Result<&'static Pinned> {
    static PINNED: std::sync::OnceLock<std::result::Result<Pinned, String>> =
        std::sync::OnceLock::new();
    PINNED
        .get_or_init(|| {
            let snapshot: rex_schema::Snapshot =
                serde_json::from_str(SNAPSHOT).map_err(|e| e.to_string())?;
            Ok(Pinned {
                methods: snapshot.methods()?,
                contracts: snapshot.contracts()?,
            })
        })
        .as_ref()
        .map_err(|e| Error::Schema(e.clone()))
}

struct Link {
    endpoint: Endpoint,
    policy: ReconnectPolicy,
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
        Self::establish(endpoint, None, None, true).await
    }

    /// Like [`Client::connect`], but a dropped connection is re-established in the background.
    ///
    /// What reconnecting does and does not do:
    ///
    /// - The new connection sends the latest reconnect token, and is checked against the pinned
    ///   revision and schema fingerprint again before any request is accepted. A server that no
    ///   longer matches stops the client (`ConnectionState::Closed`) instead of being retried.
    /// - Requests in flight when the connection dropped fail with [`Error::ConnectionLost`]. They
    ///   are never retried, because the server may have executed them.
    /// - Requests made while reconnecting fail at once with [`Error::Reconnecting`] and are not
    ///   queued.
    /// - Events are not durable and sequence numbers restart on each connection. Watch
    ///   [`Client::connection_state`]; when `generation` changes, re-attach to sessions and
    ///   reconcile state explicitly. Nothing is re-attached for you.
    pub async fn connect_reconnecting(endpoint: Endpoint, policy: ReconnectPolicy) -> Result<Self> {
        Self::establish(endpoint, None, Some(policy), true).await
    }

    /// Bootstrap for schema capture/reconnect. Does not verify the server's contract.
    /// Typed calls are still validated locally; use connect() for normal applications.
    pub async fn connect_for_capture(
        endpoint: Endpoint,
        reconnect_token: Option<&ReconnectToken>,
    ) -> Result<Self> {
        Self::establish(endpoint, reconnect_token, None, false).await
    }

    async fn establish(
        endpoint: Endpoint,
        reconnect_token: Option<&ReconnectToken>,
        policy: Option<ReconnectPolicy>,
        verify: bool,
    ) -> Result<Self> {
        // Parse the compiled-in schema first (once per process, off the async worker), so an
        // unusable one fails before any socket or task exists.
        tokio::task::spawn_blocking(|| pinned().map(|_| ()))
            .await
            .map_err(|e| Error::Schema(format!("schema load did not complete: {e}")))??;
        let (mut ws, welcome) = handshake(&endpoint, reconnect_token, verify).await?;
        // Verify before the connection loop exists, so a failure here is the real error rather
        // than a refusal from the reconnect machinery. (Nothing can have been attached yet, so no
        // events are expected; on a reconnect the same step keeps them, see `reestablish`.)
        let mut backlog = Vec::new();
        if verify {
            verify_socket(&mut ws, &mut backlog).await?;
        }
        let (tx, rx) = mpsc::channel(128);
        let (events, events_rx) = broadcast::channel(1024);
        let (state_tx, state_rx) = watch::channel(ConnectionState::Connected {
            generation: 1,
            resumed: welcome.resumed,
        });
        let max = welcome.max_message_bytes;
        let welcome = Arc::new(Mutex::new(welcome));
        let link = policy.map(|policy| Link {
            endpoint: endpoint.clone(),
            policy: policy.normalized(),
        });
        tokio::spawn(actor(
            Connection { ws, max, backlog },
            rx,
            events,
            Arc::clone(&welcome),
            state_tx,
            link,
        ));
        Ok(Self {
            tx,
            events: Arc::new(Mutex::new(events_rx)),
            counter: Arc::new(AtomicU64::new(1)),
            welcome,
            state: state_rx,
            timeout: Duration::from_secs(15),
            endpoint,
        })
    }

    fn welcome(&self) -> std::sync::MutexGuard<'_, Welcome> {
        self.welcome.lock().expect("welcome lock poisoned")
    }

    pub fn revision(&self) -> u32 {
        self.welcome().revision
    }

    /// The server's id for this client on the current connection.
    pub fn client_id(&self) -> Option<ClientId> {
        self.welcome().client_id.clone()
    }

    /// The latest reconnect token. It changes when a reconnect issues a new one.
    pub fn reconnect_token(&self) -> Option<ReconnectToken> {
        self.welcome().reconnect_token.clone()
    }

    /// Whether the server recognised the reconnect token on the current connection.
    pub fn resumed(&self) -> bool {
        self.welcome().resumed
    }

    /// The current connection state.
    pub fn connection_state(&self) -> ConnectionState {
        self.state.borrow().clone()
    }

    /// A handle for following the connection state. Unlike a raw `tokio::sync::watch` receiver
    /// it never exposes a borrow guard, which held across an `.await` would block the client.
    pub fn watch_connection(&self) -> ConnectionWatch {
        ConnectionWatch(self.state.clone())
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
        let contract = pinned()?
            .methods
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
            generation: reply.generation,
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
                .map_err(|_| self.ended())?;
            rx.await.map_err(|_| self.ended())?
        })
        .await
        .map_err(|_| Error::Timeout)?
    }

    /// The error for a call on a client whose connection loop has ended: the recorded reason if
    /// there is one (gave up reconnecting, refused by an incompatible server), not a bare
    /// "dispatcher ended".
    fn ended(&self) -> Error {
        match &*self.state.borrow() {
            ConnectionState::Closed(reason) => Error::Closed(reason.clone()),
            _ => Error::Closed("dispatcher ended".into()),
        }
    }

    pub async fn verify_contract(&self) -> Result<()> {
        let [help, creators, version] = VERIFY_METHODS;
        let help = self.call_unchecked_raw(help, json!({})).await?.value;
        let creators = self.call_unchecked_raw(creators, json!({})).await?.value;
        let version = self.call_unchecked_raw(version, json!({})).await?.value;
        check_off_thread(help, creators, version).await
    }

    pub fn validate_flavor<F: Flavor>(&self, options: &F::Options) -> Result<Value> {
        let schema = pinned()?
            .contracts
            .get(&format!("flavor/{}", F::NAME))
            .ok_or_else(|| Error::Schema("unknown flavor".into()))?;
        let value = serde_json::to_value(options)?;
        rex_schema::validate(schema, &value).map_err(Error::Schema)?;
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
        let schema = pinned()?
            .contracts
            .get(&format!("event/{}/{}", E::CREATOR, E::NAME))
            .ok_or_else(|| Error::Schema("unknown event schema".into()))?;
        rex_schema::validate(schema, &p["payload"]).map_err(Error::Schema)?;
        Ok(Some(serde_json::from_value(p["payload"].clone())?))
    }

    /// Closes the shared connection. Closing a client that has already ended, including one that
    /// gave up reconnecting, succeeds.
    pub async fn close(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Command::Close(tx)).await.is_err() {
            return Ok(());
        }

        // Either the reply or the connection loop ending first means it is closed.
        tokio::time::timeout(self.timeout, rx)
            .await
            .map(|_| ())
            .map_err(|_| Error::Timeout)
    }
}

/// A control-socket text frame, kept as the received buffer so it is not copied per message.
type Text = tungstenite::Utf8Bytes;

/// What the connection loop starts from: the verified socket, its limits, and any frames that
/// arrived while it was being verified.
struct Connection {
    ws: Socket,
    max: usize,
    backlog: Vec<Text>,
}

/// Owns the connection. Without a `Link` it ends at the first failure; with one it reconnects.
async fn actor(
    connection: Connection,
    mut commands: mpsc::Receiver<Command>,
    events: broadcast::Sender<Event>,
    welcome: Arc<Mutex<Welcome>>,
    state: watch::Sender<ConnectionState>,
    link: Option<Link>,
) {
    let Connection {
        ws,
        mut max,
        mut backlog,
    } = connection;
    let mut ws = Some(ws);
    let mut generation = 1;
    let mut resumed = false;
    // The newest token the server has issued, including one from a connection that was not
    // accepted. The public `Welcome` only ever holds the token of the accepted connection.
    let mut latest_token = welcome
        .lock()
        .expect("welcome lock poisoned")
        .reconnect_token
        .clone();
    let mut backoff = link.as_ref().map(|link| Backoff::new(&link.policy));
    let mut up_since = Instant::now();
    loop {
        let config = RunConfig {
            max,
            generation,
            reconnecting: link.is_some(),
            keepalive: link.as_ref().and_then(|link| link.policy.keepalive),
            // The server does not document whether a resumed client's event numbering restarts.
            // Do not turn that uncertainty into a reconnect loop: take the first event of a
            // resumed connection as the baseline, and require contiguity from there.
            baseline_free: generation > 1 && resumed,
        };
        let mut socket = ws
            .take()
            .expect("the loop always holds a socket at this point");
        let end = run_connection(
            &mut socket,
            &mut commands,
            &events,
            &config,
            std::mem::take(&mut backlog),
        )
        .await;
        let lost = match end.result {
            Ok(reply) => {
                state.send_replace(ConnectionState::Closed("client closed".into()));
                if let Some(reply) = reply {
                    let _ = reply.send(());
                }
                return;
            }
            Err(error) => error,
        };
        let (Some(link), Some(backoff)) = (&link, backoff.as_mut()) else {
            state.send_replace(ConnectionState::Closed(lost.to_string()));
            return;
        };

        // A connection that stayed healthy for `stable_after` starts the next outage from
        // scratch. One that dropped sooner (accepted, then dropped again) keeps counting toward
        // `max_attempts` and keeps growing the delay, so a flapping server is not hammered.
        // "Healthy" ends when the server last spoke: with a keepalive, a link that went silent and
        // took a while to be noticed does not get credit for the silence.
        let healthy_until = if config.keepalive.is_some() {
            end.last_rx
        } else {
            Instant::now()
        };
        if healthy_until.saturating_duration_since(up_since) >= link.policy.stable_after {
            backoff.reset(&link.policy);
        }

        // The failed connection may still be alive on the server's side (a bad frame, a sequence
        // gap). Close it before the new hello so the server never sees both, and say so in the
        // state first, since the close can take up to a second on a dead link.
        set_state(
            &state,
            ConnectionState::Reconnecting {
                attempt: backoff.attempts + 1,
            },
        );
        close_quietly(&mut socket).await;
        match reconnect(
            &mut commands,
            link,
            &state,
            backoff,
            &mut latest_token,
            lost,
        )
        .await
        {
            Reconnected::Up(new_ws, mut new_welcome, new_backlog) => {
                generation += 1;
                max = new_welcome.max_message_bytes;
                resumed = new_welcome.resumed;
                // A welcome that issues no token must not erase the one we already hold.
                if new_welcome.reconnect_token.is_none() {
                    new_welcome.reconnect_token = latest_token.clone();
                }
                latest_token = new_welcome.reconnect_token.clone();
                *welcome.lock().expect("welcome lock poisoned") = new_welcome;
                ws = Some(new_ws);
                backlog = new_backlog;
                up_since = Instant::now();
                state.send_replace(ConnectionState::Connected {
                    generation,
                    resumed,
                });
            }
            Reconnected::Stop => return,
        }
    }
}

type Pending = HashMap<String, oneshot::Sender<Response>>;

struct RunConfig {
    max: usize,
    generation: u64,
    reconnecting: bool,
    keepalive: Option<Duration>,
    baseline_free: bool,
}

/// A WebSocket frame, reduced to what the control protocol cares about.
enum Frame {
    Text(Text),
    Ping(tungstenite::Bytes),
    Skip,
}

/// The one place control-socket frames are interpreted. Ping replies are left to the caller
/// because sending is not cancel-safe inside `select!`.
fn classify(frame: Option<std::result::Result<Message, tungstenite::Error>>) -> Result<Frame> {
    match frame {
        Some(Ok(Message::Text(text))) => Ok(Frame::Text(text)),
        Some(Ok(Message::Ping(payload))) => Ok(Frame::Ping(payload)),
        Some(Ok(Message::Pong(_))) => Ok(Frame::Skip),
        Some(Ok(Message::Close(close))) => Err(Error::Closed(format!("{close:?}"))),
        None => Err(Error::Closed("EOF".into())),
        Some(Err(error)) => Err(transport(error)),
        Some(Ok(_)) => Err(Error::Protocol("binary/unsupported control frame".into())),
    }
}

/// The next text frame, answering pings on the way. For use outside `select!`.
async fn next_text(ws: &mut Socket) -> Result<Text> {
    loop {
        match classify(ws.next().await)? {
            Frame::Text(text) => return Ok(text),
            Frame::Ping(payload) => ws.send(Message::Pong(payload)).await.map_err(transport)?,
            Frame::Skip => {}
        }
    }
}

/// Says goodbye on a connection we are abandoning, without waiting long for a peer that may be
/// gone: the server keeps a client that vanishes abruptly for a while. Failures are irrelevant.
async fn close_quietly(ws: &mut Socket) {
    let _ = send_bounded(ws, Message::Close(None), Some(Duration::from_secs(1))).await;
}

/// The base time the connection loop waits on one write before declaring the link dead.
const MAX_WRITE_STALL: Duration = Duration::from_secs(5);

/// The slowest rate (bytes per second) at which a peer is expected to take a write. A large
/// request on a slow but moving link gets time proportional to its size instead of being cut off
/// at the base limit.
const MIN_WRITE_RATE: f64 = 50_000.0;

/// How long one write of `bytes` may take: three keepalive intervals but at most
/// `MAX_WRITE_STALL`, plus time at `MIN_WRITE_RATE`. `None` when there is no keepalive.
fn write_limit(keepalive: Option<Duration>, bytes: usize) -> Option<Duration> {
    let base = keepalive?.saturating_mul(3).min(MAX_WRITE_STALL);
    Some(base + Duration::from_secs_f64(bytes as f64 / MIN_WRITE_RATE))
}

/// Sends a frame, giving up after `limit`. A peer that has stopped reading, such as a half-open
/// link with a full send buffer, would otherwise block the connection loop in the write, and the
/// loop is also what checks that the link is alive.
async fn send_bounded(ws: &mut Socket, message: Message, limit: Option<Duration>) -> Result<()> {
    let send = ws.send(message);
    match limit {
        None => send.await.map_err(transport),
        Some(limit) => match tokio::time::timeout(limit, send).await {
            Ok(result) => result.map_err(transport),
            Err(_) => Err(Error::Closed(format!(
                "write stalled for {limit:?}; assuming the link is dead"
            ))),
        },
    }
}

/// Publishes `next` unless it is already the current state, so a watcher is woken once per real
/// transition (`send_replace` would notify even for an identical value).
fn set_state(state: &watch::Sender<ConnectionState>, next: ConnectionState) {
    state.send_if_modified(|current| {
        if *current == next {
            false
        } else {
            *current = next;
            true
        }
    });
}

/// Serves one connection until it fails (`Err`) or the caller closes it (`Ok`). Event sequence
/// numbers are per connection, so `last_seq` starts over on every call. `backlog` holds frames
/// that arrived while the connection was being verified, before this loop could own it.
///
/// With `keepalive`, a silent server is pinged every interval, the connection is declared lost
/// when nothing at all has arrived for three intervals, and a write that stalls for that long
/// counts as the same thing.
async fn run_connection(
    ws: &mut Socket,
    commands: &mut mpsc::Receiver<Command>,
    events: &broadcast::Sender<Event>,
    config: &RunConfig,
    backlog: Vec<Text>,
) -> RunEnd {
    let mut pending = Pending::new();
    let mut last_seq = None;
    // A stalled write blocks every other command and `close()` until it gives up, so the base
    // limit is short; large writes get extra time in proportion to their size.
    let quick_limit = write_limit(config.keepalive, 0);
    let mut ticker = config.keepalive.map(|period| {
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker
    });
    let mut last_rx = Instant::now();
    let result: Result<Option<oneshot::Sender<()>>> = async {
        for text in &backlog {
            handle_text(text, &mut pending, &mut last_seq, config, events)?;
        }
        loop {
            // Cancelled/timed-out callers don't accumulate pending entries forever.
            pending.retain(|_, tx| !tx.is_closed());
            tokio::select! {
                command = commands.recv() => match command {
                    Some(Command::Call { id, method, payload, reply }) => {
                        if pending.len() >= 128 {
                            let _ = reply.send(Err(Error::Protocol("128 in-flight request limit".into())));
                            continue;
                        }
                        let request = serde_json::to_string(
                            &json!({"type":"request","id":id,"method":method,"payload":payload}),
                        )?;
                        if request.len() > config.max {
                            let _ = reply.send(Err(Error::Protocol("request exceeds message limit".into())));
                            continue;
                        }
                        pending.insert(id, reply);
                        let limit = write_limit(config.keepalive, request.len());
                        let write_started = Instant::now();
                        send_bounded(ws, Message::text(request), limit).await?;
                        // The loop could not read while it wrote. A write that had to wait for
                        // the peer to drain it (longer than a keepalive interval) shows the peer
                        // is taking data, so do not let the stale read clock call it dead.
                        if config.keepalive.is_some_and(|period| write_started.elapsed() >= period) {
                            last_rx = Instant::now();
                        }
                    }
                    Some(Command::Close(reply)) => {
                        close_quietly(ws).await;
                        // Answered by the caller once the state says Closed, so `close()`
                        // returning means `connection_state()` is already Closed.
                        return Ok(Some(reply));
                    }
                    None => {
                        close_quietly(ws).await;
                        return Ok(None);
                    }
                },
                frame = ws.next() => {
                    last_rx = Instant::now();
                    match classify(frame)? {
                        Frame::Text(text) => {
                            handle_text(&text, &mut pending, &mut last_seq, config, events)?;
                        }
                        Frame::Ping(payload) => {
                            send_bounded(ws, Message::Pong(payload), quick_limit).await?;
                        }
                        Frame::Skip => {}
                    }
                },
                _ = async {
                    match ticker.as_mut() {
                        Some(ticker) => { ticker.tick().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    let silent = last_rx.elapsed();
                    // The third tick lands a hair under three intervals after the last frame, so
                    // compare against two and a half: "about three intervals", not four.
                    if config.keepalive.is_some_and(|period| {
                        silent.saturating_mul(2) > period.saturating_mul(5)
                    }) {
                        return Err(Error::Closed(format!(
                            "nothing received for {silent:?}; assuming the link is dead"
                        )));
                    }

                    // Traffic already proves the link is alive; only probe one that has gone quiet.
                    if config.keepalive.is_some_and(|period| silent >= period / 2) {
                        send_bounded(ws, Message::Ping(Default::default()), quick_limit).await?;
                    }
                },
            }
        }
    }
    .await;
    let message = match &result {
        Ok(_) => "client closed".to_string(),
        Err(e) => e.to_string(),
    };
    for (_, reply) in pending {
        let error = if config.reconnecting && result.is_err() {
            Error::ConnectionLost(message.clone())
        } else {
            Error::Closed(message.clone())
        };
        let _ = reply.send(Err(error));
    }
    RunEnd { result, last_rx }
}

/// How a connection ended, and when the server last said anything on it.
struct RunEnd {
    /// `Ok` is a close requested by the caller; its reply, if any, is answered after the state
    /// has been published. `Err` is the failure.
    result: Result<Option<oneshot::Sender<()>>>,
    last_rx: Instant,
}

/// Routes one control frame: answers the waiting request, or publishes the event.
fn handle_text(
    text: &str,
    pending: &mut Pending,
    last_seq: &mut Option<u64>,
    config: &RunConfig,
    events: &broadcast::Sender<Event>,
) -> Result<()> {
    let message: Value = serde_json::from_str(text)?;
    match message.get("type").and_then(Value::as_str) {
        Some("response") => {
            let id = message["id"]
                .as_str()
                .ok_or_else(|| Error::Protocol("response id not string".into()))?;
            // Decode before taking the waiter: a malformed reply tears the connection down, and
            // the waiter must still be in `pending` so it is told the outcome is unknown.
            if pending.contains_key(id) {
                let response = decode_response(&message, config.generation)?;
                if let Some(reply) = pending.remove(id) {
                    let _ = reply.send(response);
                }
            }
        }
        Some("event") => {
            let seq = message["seq"]
                .as_u64()
                .ok_or_else(|| Error::Protocol("event seq missing".into()))?;
            let expected = match *last_seq {
                Some(last) => Some(
                    last.checked_add(1)
                        .ok_or_else(|| Error::Protocol("event sequence number overflow".into()))?,
                ),
                None if config.baseline_free => None,
                None => Some(1),
            };
            if expected.is_some_and(|expected| seq != expected) {
                return Err(Error::Protocol(format!(
                    "event sequence gap: {} -> {seq}",
                    last_seq.unwrap_or(0)
                )));
            }
            *last_seq = Some(seq);
            let payload = message
                .get("payload")
                .cloned()
                .ok_or_else(|| Error::Protocol("event payload missing".into()))?;
            let _ = events.send(Event {
                seq,
                generation: config.generation,
                payload,
            });
        }
        Some(_) => {}
        None => return Err(Error::Protocol("message type missing".into())),
    }
    Ok(())
}

/// The one place a response frame becomes a reply or an API error. The outer `Err` is a
/// malformed frame (tears the connection down); the inner one is the server's answer. Every
/// response, error or not, must carry its `seq`.
fn decode_response(message: &Value, generation: u64) -> Result<Response> {
    let seq = message["seq"]
        .as_u64()
        .ok_or_else(|| Error::Protocol("response seq missing".into()))?;
    if let Some(e) = message.get("error").filter(|e| !e.is_null()) {
        return Ok(Err(Error::Api {
            code: e["code"]
                .as_str()
                .ok_or_else(|| Error::Protocol("invalid error code".into()))?
                .into(),
            status: e["status"]
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .ok_or_else(|| Error::Protocol("invalid error status".into()))?,
            message: e["message"]
                .as_str()
                .ok_or_else(|| Error::Protocol("invalid error message".into()))?
                .into(),
        }));
    }
    let value = message
        .get("payload")
        .cloned()
        .ok_or_else(|| Error::Protocol("response payload missing".into()))?;
    Ok(Ok(Reply {
        seq,
        generation,
        value,
    }))
}

enum Reconnected {
    Up(Socket, Welcome, Vec<Text>),
    Stop,
}

enum Wait<T> {
    Done(T),
    Shutdown(Option<oneshot::Sender<()>>),
}

/// Runs `fut` while answering commands that arrive meanwhile: calls are refused (never queued),
/// and a close request or dropped handles end the wait.
async fn wait_serving<T>(
    fut: impl Future<Output = T>,
    commands: &mut mpsc::Receiver<Command>,
) -> Wait<T> {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            out = &mut fut => return Wait::Done(out),
            command = commands.recv() => match command {
                Some(Command::Call { reply, .. }) => {
                    let _ = reply.send(Err(Error::Reconnecting));
                }
                Some(Command::Close(reply)) => return Wait::Shutdown(Some(reply)),
                None => return Wait::Shutdown(None),
            },
        }
    }
}

/// Failures that a later attempt can plausibly cure: connection-level ones, including a socket
/// that closes before the welcome, which is what a restarting server looks like.
///
/// Not retried: a revision mismatch and a server whose answers this build cannot read. Those are
/// about compatibility and do not improve with time.
fn retryable(error: &Error) -> bool {
    matches!(
        error,
        Error::Transport(_) | Error::Timeout | Error::Closed(_)
    )
}

/// The server (or a gateway in front of it) answered and said no: an API error, a refused
/// upgrade, or a schema that differs from the pinned one. Right after a restart that can be
/// transient (a gateway that has not found its backend yet, creators still loading), so allow a
/// few tries; a refusal that persists is real and ends the client.
fn is_refusal(error: &Error) -> bool {
    // A frame that is not JSON while verifying is what a gateway in mid-restart can send; if the
    // server really does speak nonsense, the budget ends it.
    matches!(error, Error::Schema(_) | Error::Api { .. } | Error::Json(_))
}

/// Refusals always tolerated by one reconnect, however short the backoff makes them. Beyond
/// this, `ReconnectPolicy::refusal_grace` decides, so the tolerance is a span of time and not
/// just a count that a short `initial_delay` could use up in milliseconds.
const MAX_REFUSAL_RETRIES: u32 = 3;

/// Whether to keep going after another refusal: fewer than `MAX_REFUSAL_RETRIES` so far, or the
/// first one is still younger than `grace`.
fn refusal_tolerated(first: &mut Option<Instant>, so_far: u32, grace: Duration) -> bool {
    let since = *first.get_or_insert_with(Instant::now);
    so_far < MAX_REFUSAL_RETRIES || since.elapsed() < grace
}

fn next_delay(current: Duration, policy: &ReconnectPolicy) -> Duration {
    current.saturating_mul(2).min(policy.max_delay)
}

/// Attempts and delay since the last connection that proved stable.
struct Backoff {
    attempts: u32,
    delay: Duration,
}

impl Backoff {
    fn new(policy: &ReconnectPolicy) -> Self {
        Self {
            attempts: 0,
            delay: policy.initial_delay,
        }
    }

    fn reset(&mut self, policy: &ReconnectPolicy) {
        *self = Self::new(policy);
    }
}

async fn reconnect(
    commands: &mut mpsc::Receiver<Command>,
    link: &Link,
    state: &watch::Sender<ConnectionState>,
    backoff: &mut Backoff,
    latest_token: &mut Option<ReconnectToken>,
    mut last_error: Error,
) -> Reconnected {
    let mut refusals = 0;
    let mut first_refusal = None;
    loop {
        if link
            .policy
            .max_attempts
            .is_some_and(|max| backoff.attempts >= max)
        {
            state.send_replace(ConnectionState::Closed(format!(
                "gave up reconnecting after {} attempts; last error: {last_error}",
                backoff.attempts
            )));
            return Reconnected::Stop;
        }
        set_state(
            state,
            ConnectionState::Reconnecting {
                attempt: backoff.attempts + 1,
            },
        );
        if backoff.attempts > 0 {
            match wait_serving(tokio::time::sleep(backoff.delay), commands).await {
                Wait::Done(()) => {}
                Wait::Shutdown(reply) => return shut_down(reply, state),
            }
            backoff.delay = next_delay(backoff.delay, &link.policy);
        }
        backoff.attempts += 1;
        let outcome = wait_serving(reestablish(&link.endpoint, &mut *latest_token), commands).await;
        match outcome {
            Wait::Done(Ok((ws, new_welcome, backlog))) => {
                return Reconnected::Up(ws, new_welcome, backlog);
            }
            Wait::Done(Err(error)) => {
                if is_refusal(&error) {
                    if refusal_tolerated(&mut first_refusal, refusals, link.policy.refusal_grace) {
                        refusals += 1;
                        last_error = error;
                        continue;
                    }
                } else if retryable(&error) {
                    last_error = error;
                    continue;
                }
                state.send_replace(ConnectionState::Closed(format!(
                    "reconnect refused: {error}"
                )));
                return Reconnected::Stop;
            }
            Wait::Shutdown(reply) => return shut_down(reply, state),
        }
    }
}

fn shut_down(
    reply: Option<oneshot::Sender<()>>,
    state: &watch::Sender<ConnectionState>,
) -> Reconnected {
    state.send_replace(ConnectionState::Closed("client closed".into()));
    if let Some(reply) = reply {
        let _ = reply.send(());
    }
    Reconnected::Stop
}

/// Opens a new connection with the newest token and, when asked, verifies it. Returns frames that
/// arrived during verification so the connection loop can process them in order.
///
/// `latest_token` is updated as soon as the server issues a token, even if verification then
/// fails, so the next attempt presents it. That is internal bookkeeping: the token the client
/// reports publicly only changes when a connection is accepted.
async fn reestablish(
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
async fn verify_socket(ws: &mut Socket, backlog: &mut Vec<Text>) -> Result<()> {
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
async fn handshake(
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

/// The calls whose answers fingerprint the live schema, in the order `check_live_contract`
/// takes them. Both the explicit check and the connection check use this list.
const VERIFY_METHODS: [&str; 3] = ["help.all", "block_creator.list", "server.version"];

/// Compiling the live schema is CPU-heavy; keep it off the async worker.
async fn check_off_thread(help: Value, creators: Value, version: Value) -> Result<()> {
    tokio::task::spawn_blocking(move || check_live_contract(help, creators, version))
        .await
        .map_err(|e| Error::Schema(format!("contract check did not complete: {e}")))?
}

fn check_live_contract(help: Value, creators: Value, version: Value) -> Result<()> {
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
        let s: api::RexProcessResponse = serde_json::from_value(json!({"last_exit":null})).unwrap();
        assert!(s.last_exit.is_none());
        assert!(serde_json::from_value::<api::RexProcessResponse>(json!({})).is_err());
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
    fn reconnect_delay_doubles_up_to_the_cap() {
        let policy = ReconnectPolicy::default()
            .with_initial_delay(Duration::from_millis(100))
            .with_max_delay(Duration::from_millis(350));
        let mut delay = policy.initial_delay;
        let mut seen = Vec::new();
        for _ in 0..4 {
            seen.push(delay.as_millis());
            delay = next_delay(delay, &policy);
        }
        assert_eq!(seen, [100, 200, 350, 350]);
    }

    #[test]
    fn every_response_needs_a_seq_and_errors_are_the_servers_answer() {
        let ok = decode_response(&json!({"seq":3,"payload":{"a":1}}), 4)
            .unwrap()
            .unwrap();
        assert_eq!(
            (ok.seq, ok.generation, ok.value["a"].clone()),
            (3, 4, json!(1))
        );

        let refused = json!({"seq":3,"error":{"code":"forbidden","status":403,"message":"no"}});
        assert!(matches!(
            decode_response(&refused, 1).unwrap(),
            Err(Error::Api { status: 403, .. })
        ));

        // An error reply without `seq` is as malformed as a success reply without one.
        let no_seq = json!({"error":{"code":"forbidden","status":403,"message":"no"}});
        assert!(matches!(
            decode_response(&no_seq, 1),
            Err(Error::Protocol(_))
        ));
        assert!(matches!(
            decode_response(&json!({"seq":1}), 1),
            Err(Error::Protocol(_))
        ));
    }

    #[test]
    fn an_unchanged_state_does_not_wake_watchers_again() {
        let (tx, mut rx) = watch::channel(ConnectionState::Connected {
            generation: 1,
            resumed: false,
        });
        let lost = ConnectionState::Reconnecting { attempt: 1 };
        set_state(&tx, lost.clone());
        assert!(rx.has_changed().unwrap());
        rx.mark_unchanged();
        set_state(&tx, lost);
        assert!(!rx.has_changed().unwrap(), "same state published twice");
        set_state(&tx, ConnectionState::Reconnecting { attempt: 2 });
        assert!(rx.has_changed().unwrap());
    }

    /// A peer that never takes a byte: reads never produce a frame, writes never complete.
    struct Stalled;

    impl Stream for Stalled {
        type Item = std::result::Result<Message, tungstenite::Error>;

        fn poll_next(
            self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Pending
        }
    }

    impl Sink<Message> for Stalled {
        type Error = tungstenite::Error;

        fn poll_ready(
            self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::result::Result<(), Self::Error>> {
            std::task::Poll::Pending
        }

        fn start_send(self: Pin<&mut Self>, _: Message) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::result::Result<(), Self::Error>> {
            std::task::Poll::Pending
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::result::Result<(), Self::Error>> {
            std::task::Poll::Pending
        }
    }

    #[tokio::test]
    async fn a_write_that_never_completes_is_reported_as_a_dead_link() {
        let mut socket: Socket = Box::pin(Stalled);
        let started = Instant::now();
        let error = send_bounded(
            &mut socket,
            Message::Ping(Default::default()),
            Some(Duration::from_millis(50)),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&error, Error::Closed(why) if why.contains("write stalled")),
            "{error:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn write_limits_scale_with_size_but_have_a_short_base() {
        assert_eq!(write_limit(None, 1_000_000), None);
        let tick = Some(Duration::from_millis(100));
        // Small writes: three intervals.
        assert_eq!(write_limit(tick, 0), Some(Duration::from_millis(300)));
        // Default keepalive: the base is capped, so a stall is noticed in seconds, not a minute.
        let default = write_limit(Some(Duration::from_secs(20)), 0).unwrap();
        assert_eq!(default, MAX_WRITE_STALL);
        // A near-1 MiB request on a slow link gets proportionally longer than the base.
        let big = write_limit(Some(Duration::from_secs(20)), 1_000_000).unwrap();
        assert!(big >= MAX_WRITE_STALL + Duration::from_secs(19), "{big:?}");
    }

    #[test]
    fn only_transient_errors_are_retried() {
        assert!(retryable(&Error::Transport("x".into())));
        assert!(retryable(&Error::Timeout));
        assert!(retryable(&Error::Closed("EOF before welcome".into())));
        assert!(!retryable(&Error::Protocol("x".into())));
        assert!(!retryable(&Error::Schema("x".into())));
        let refused = Error::Api {
            code: "forbidden".into(),
            status: 403,
            message: "no".into(),
        };
        assert!(!retryable(&refused));
    }

    #[test]
    fn degenerate_policies_are_corrected() {
        let policy = ReconnectPolicy::default()
            .with_initial_delay(Duration::ZERO)
            .with_max_delay(Duration::ZERO)
            .with_keepalive(Some(Duration::ZERO))
            .with_stable_after(Duration::ZERO)
            .normalized();
        assert_eq!(policy.keepalive, Some(ReconnectPolicy::MIN_DELAY));
        assert_eq!(policy.initial_delay, ReconnectPolicy::MIN_DELAY);
        assert_eq!(policy.max_delay, ReconnectPolicy::MIN_DELAY);
        assert_eq!(policy.stable_after, ReconnectPolicy::MIN_STABLE);

        let inverted = ReconnectPolicy::default()
            .with_initial_delay(Duration::from_secs(5))
            .with_max_delay(Duration::from_secs(1))
            .normalized();
        assert_eq!(inverted.max_delay, Duration::from_secs(5));
        assert_eq!(
            ReconnectPolicy::default().stable_after,
            Duration::from_secs(30),
            "a connection is trusted after 30 s by default"
        );

        // Nothing may be large enough to overflow Instant arithmetic.
        let huge = ReconnectPolicy::default()
            .with_initial_delay(Duration::MAX)
            .with_max_delay(Duration::MAX)
            .with_keepalive(Some(Duration::MAX))
            .normalized();
        assert_eq!(huge.initial_delay, ReconnectPolicy::MAX_DURATION);
        assert_eq!(huge.max_delay, ReconnectPolicy::MAX_DURATION);
        assert_eq!(huge.keepalive, Some(ReconnectPolicy::MAX_DURATION));
        assert!(Instant::now().checked_add(huge.max_delay).is_some());
    }

    #[test]
    fn url_decodes_unix() {
        match Endpoint::parse("unix:///tmp/a%20b.sock").unwrap() {
            Endpoint::Unix(p) => assert_eq!(p, PathBuf::from("/tmp/a b.sock")),
            _ => panic!(),
        }
    }
}
