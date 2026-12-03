use crate::{
    ClientId, ConnectionState, Endpoint, Error, Event, ReconnectPolicy, ReconnectToken, Reply,
    Result,
    endpoint::{Socket, transport},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::{self, Message};

mod handshake;
use handshake::reestablish;
pub(super) use handshake::{handshake, verify_socket};

#[derive(Clone)]
pub(super) struct Welcome {
    pub(super) revision: u32,
    pub(super) max_message_bytes: usize,
    pub(super) client_id: Option<ClientId>,
    pub(super) reconnect_token: Option<ReconnectToken>,
    pub(super) resumed: bool,
}

pub(super) struct Link {
    pub(super) endpoint: Endpoint,
    pub(super) policy: ReconnectPolicy,
}

pub(super) type Response = Result<Reply<Value>>;

pub(super) enum Command {
    Call {
        id: String,
        method: String,
        payload: Value,
        reply: oneshot::Sender<Response>,
    },
    Close(oneshot::Sender<()>),
}

/// A control-socket text frame, kept as the received buffer so it is not copied per message.
type Text = tungstenite::Utf8Bytes;

/// What the connection loop starts from: the verified socket, its limits, and any frames that
/// arrived while it was being verified.
pub(super) struct Connection {
    pub(super) ws: Socket,
    pub(super) max: usize,
    pub(super) backlog: Vec<Text>,
}

/// Owns the connection. Without a `Link` it ends at the first failure; with one it reconnects.
pub(super) async fn actor(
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

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{Sink, Stream};
    use std::pin::Pin;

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
}
