use crate::{
    BlockEvent, ClientId, Endpoint, Flavor, Method, ReconnectToken, SNAPSHOT,
    connection::{Command, Connection, Link, Welcome, actor, handshake, verify_socket},
    discovery::{VERIFY_METHODS, check_off_thread},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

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
        let contract = method_contract(M::NAME)?;
        let payload = serde_json::to_value(request)?;
        validate_call_value(M::NAME, "request", &contract.input, &payload)?;
        let reply = self.call_unchecked_raw(M::NAME, payload).await?;
        decode_reply(M::NAME, &contract.output, reply)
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
        matching_block_payload(event, E::CREATOR, E::NAME)
            .map(decode_block_payload::<E>)
            .transpose()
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

fn method_contract(name: &str) -> Result<&'static rex_schema::Method> {
    pinned()?
        .methods
        .get(name)
        .ok_or_else(|| Error::Schema(format!("unknown generated method {name}")))
}

fn validate_call_value(name: &str, part: &str, schema: &Value, value: &Value) -> Result<()> {
    rex_schema::validate(schema, value).map_err(|e| Error::Schema(format!("{name} {part}: {e}")))
}

fn decode_reply<T: DeserializeOwned>(
    name: &str,
    schema: &Value,
    reply: Reply<Value>,
) -> Result<Reply<T>> {
    validate_call_value(name, "response", schema, &reply.value)?;
    Ok(Reply {
        seq: reply.seq,
        generation: reply.generation,
        value: serde_json::from_value(reply.value)?,
    })
}

fn matching_block_payload<'a>(event: &'a Event, creator: &str, name: &str) -> Option<&'a Value> {
    if event.payload["type"] != "session_event" {
        return None;
    }
    let event = event.payload.pointer("/payload/event")?;
    let payload = &event["payload"];
    (event["type"] == "block_event"
        && payload["creator_name"] == creator
        && payload["name"] == name)
        .then(|| &payload["payload"])
}

fn decode_block_payload<E: BlockEvent>(payload: &Value) -> Result<E::Payload> {
    let schema = pinned()?
        .contracts
        .get(&format!("event/{}/{}", E::CREATOR, E::NAME))
        .ok_or_else(|| Error::Schema("unknown event schema".into()))?;
    rex_schema::validate(schema, payload).map_err(Error::Schema)?;
    Ok(serde_json::from_value(payload.clone())?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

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
}
