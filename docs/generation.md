# Schema-generated native Rex Rust client

Detailed guide to the native client, schema generator, compatibility checks, and supported schema subset. Run the commands below from the repository root.

Current snapshot: **Rex Server `1.0.0-preview.1`, API 31**. Generates **107 method bindings, 5 flavor-option types, and 17 block-event bindings** from the actual server's data.

## Layout

```text
codegen/src/lib.rs           Compiler module declarations and re-exports
codegen/src/snapshot.rs      Snapshot discovery and drift checker
codegen/src/compiler.rs      Rust API generation
codegen/src/schema.rs        Supported schema subset and runtime validator
codegen/src/main.rs          Standalone offline generator executable
codegen/tests/               Generator and compatibility tests
schema/snapshot.json        Pinned server metadata + /api/help + block_creator.list
build.rs                    Automatic offline generation on cargo build
src/lib.rs                  Client module declarations and re-exports
src/api.rs                  Includes the generated API
src/client.rs               Public typed client and contract adapter
src/wire.rs                 Wire types, traits, and pinned schema artifacts
src/connection.rs           WebSocket dispatcher and reconnect loop
src/discovery.rs             Live contract verification and capture
src/bin/codegen.rs           Capture/check/promote/generate/verify workflow
examples/inspect.rs          Read-only concurrent typed calls
generated/api.rs             Inspectable generated API copy (not edited manually)
tests/                      Transport, CLI safety, and live read-only tests
```

`build.rs` regenerates the compiled API into Cargo's OUT_DIR whenever the pinned snapshot changes. `generated/api.rs` is an inspectable export of the same output, not a second source of truth. Compilation never fetches schemas, starts Rex, or executes `rex`.

## Formatting

```sh
just fmt
just fmt-check
```

This runs stable rustfmt and enforces blank lines between adjacent functions/items and between imports and the following item, including the exported generated API. No nightly toolchain is required.

## Build and verify

From this directory:

```sh
cargo build --locked
cargo test --workspace --locked
cargo run --bin rex-codegen -- verify
cargo run --example inspect
```

The last two connect to the running server but perform read-only calls only. Explicit live test:

```sh
cargo test --test transport live_read_only_contract_and_concurrent_calls -- --ignored
```

Endpoint selection:

- `REX_SERVER=unix:///.../server.sock`, with percent-encoded paths supported.
- On macOS, defaults to `~/Library/Application Support/rex/server.sock`.
- On other Unix systems, defaults to `$XDG_RUNTIME_DIR/rex/server.sock`; configure explicitly if your install differs.
- For explicit capture/verification, use `--socket /absolute/path` or `--url https://host:port`.
- Native HTTP(S)/WS(S) network URLs use normal TLS verification. Rex admission/identity still applies. This implementation does **not** provide SSH tunneling, embedded Tailscale identity transport, Windows named pipes, or host-label resolution. A plain TCP listener is not made secure by this client.

## Refresh for the actual installed server

### 1. Capture a candidate without replacing the baseline

```sh
cargo run --bin rex-codegen -- capture --out schema/candidate.json
```

Capture fetches **`GET /api/help` over HTTP** and calls `server.version` and `block_creator.list` over the native WebSocket. There are no shell commands or `rex` subprocesses. The candidate is validated by the generator before being written. Writes use a temporary file and rename.

Capturing directly to a file named `snapshot.json` is refused: first inspect a candidate. A bootstrap connection uses the compiled wire revision. If a future server no longer accepts that revision, capture fails explicitly rather than guessing a new protocol.

### 2. Check changes

```sh
cargo run --bin rex-codegen -- check \
  --old schema/snapshot.json --new schema/candidate.json
```

Machine-readable JSON reports:

```json
{
  "old_revision": 31,
  "new_revision": 31,
  "added": [],
  "removed": [],
  "changed": [],
  "needs_review": false
}
```

Exit codes:

- **0:** no existing contracts changed/removed; additions are listed.
- **2:** existing contracts changed/removed, or API revision changed, and need review.
- **1:** malformed snapshot, unsupported schema/generator construct, I/O or connection failure.

The checker is deliberately **conservative**, not a proof of JSON Schema subtyping: changing an existing contract or the API revision is review-required, even if a particular change might be backward-compatible. Additions still require regeneration before using them, and default live verification rejects a fingerprint mismatch until rebuilt.

Documentation text changes alone don't create schema drift. Property names such as `description` are preserved correctly; only schema annotation positions are stripped. Default annotations remain in the fingerprint. Required/enum order is canonicalized.

### 3. Promote after review

```sh
cargo run --bin rex-codegen -- promote \
  --snapshot schema/candidate.json --out schema/snapshot.json
```

If existing contracts changed/removed or the API revision changed, this refuses unless explicitly acknowledged:

```sh
cargo run --bin rex-codegen -- promote \
  --snapshot schema/candidate.json --out schema/snapshot.json --accept-breaking
```

`--accept-breaking` acknowledges schema drift; **it never disables generator capability checks**. Unsupported schema keywords/types still fail.

### 4. Rebuild and test

```sh
cargo build --locked
cargo test --workspace --locked
cargo run --bin rex-codegen -- verify
```

Generated API revision comes from the captured server metadata, not a manually maintained `API_REVISION` constant. A schema change produces actual Rust types, so incompatible downstream code can also fail to compile instead of being silently accepted.

### Standalone/offline generator

The `rex-schema` package can run independently of the main client. This is useful if the main client cannot build after an incompatible snapshot change:

```sh
cargo run -p rex-schema -- check schema/snapshot.json schema/candidate.json
cargo run -p rex-schema -- generate schema/snapshot.json generated/api.rs
```

Both root and standalone generation report unsupported constructs before writing generated source. The root workflow provides the atomic writes/promotion gate; use it for normal updates.

## What is generated

- `api::methods::SessionCreate`, `SessionAttach`, `SessionDestroy`, etc.
- `api::methods::RexPorts`, `...Write`, `...Process`, etc.
- Request/response structs, nested objects, map values, enums, disjoint unions, and recursive object anchors. A reference to a nullable object anchor is `Option<Box<T>>`; a required reference must still be present on the wire.
- Typed `Client` methods (`server_version()`, `session_list()`, `session_attach(&request)`, `terminal_ports(&request)`, etc.).
- Generated `new(...)` constructors requiring all required fields, `Default` where nothing is required, and typed `with_*` / `without_*` setters for optional fields.
- `api::flavors::RexShell`, `RexDial`, etc., with typed options.
- `api::block_events::RexPortsChanged`, etc., with typed payloads.
- Snapshot-derived API revision and SHA-256 contract fingerprint.
- Machine-readable manifest with counts and explicitly opaque schema positions.

Type names for Rex's own block creators drop the vendor and creator: `com.superlogical.terminal.format` generates `RexFormat`, `RexFormatRequest`, `RexFormatRequestArgs` and so on, and a flavor such as `com.superlogical.tunnel.dial` generates `RexDial`. Names from other namespaces keep their full path. Because the creator is dropped, two Rex creators that ever define the same item name would collide; generation then fails with a collision error for review instead of renaming one silently. The typed `Client` methods keep the creator (`terminal_format`, `tunnel_info`).

The terminal `format` argument is the open enum `TerminalFormat` (`Text`, `Html`, `Vt`, plus `Unknown(String)` for future values), set by an explicit rule in `codegen/src/semantic.rs`.

Inspect the exported file:

```sh
cargo run -p rex-schema -- generate schema/snapshot.json generated/api.rs
```

The manifest is written beside it as `generated/api.rs.manifest.json`.

### Strictness and data fidelity

- Unknown schema keywords, unsupported unions/composition, external/unresolved references, invalid required declarations, and name collisions fail generation with a path.
- Missing schemas fail rather than silently becoming JSON, except a small explicit allowlist for currently documented dynamic methods (`help.all`, output of `block.method` and `session.help`).
- Explicitly unconstrained schema positions become `serde_json::Value` and appear in `opaque_paths`. Examples: arbitrary action args, arbitrary creator options, JSON Schema documents themselves. These are not hidden generator fallbacks.
- Closed objects have `deny_unknown_fields`. Open objects preserve additional properties in a flattened map; typed additional-property maps are supported.
- Optional fields use `Field<T>` to preserve **missing** separately from **present null**. Nullable required fields still must be present.
- Generic integer types support signed/unsigned 64-bit JSON through `Integer`; nonnegative-only schemas use `u64`. No narrowing to u16/u32 silently drops schema bounds: the runtime validator checks those bounds.
- Runtime typed calls validate both outgoing and incoming JSON against the generated contract, including enums, bounds, array lengths, object keys, required/null distinctions, and RFC3339 date-time.
- Numeric JSON integers are expected in integral JSON number representation; arbitrary-precision integers beyond the serde_json signed/unsigned 64-bit range are not supported. Number schemas use f64.
- Disjoint `anyOf` branches can include bare type sets and the literal `false`. Terminal environment values are generated as a typed union of string, number, null, and `False`; `true` is rejected.
- Defaults are annotations, **not automatically filled** into requests. Missing fields remain absent.
- Free-text `validation_notes` are not executable schemas. Rules such as “send exactly one of these IDs” are still enforced by Rex; the generator does not pretend to infer business rules from prose.

Supported schema subset is explicit in `codegen/src/schema.rs`. New `oneOf`, `allOf`, patterns, different formats, boolean schemas, unsupported type unions, etc. cause an actionable error rather than a fallback. Extend the compiler/validator together and add tests when Rex introduces a new construct.

## Semantic wrappers and open enums

The generator applies explicit, audited refinements in `codegen/src/semantic.rs` where Rex's schemas only say `string` or `integer`:

- `SessionId` / `BlockId`: distinct private-string wrappers across requests and responses, including prefixed fields such as `focused_block_id` and nullable ID lists. Parse external strings with `SessionId::parse(...)`, `BlockId::parse(...)`, or `str::parse`. There is no infallible `From<String>`/`From<&str>` that bypasses prefix checks.
- `Uid`, `Gid`, `Pid`: distinct nonnegative numeric wrappers with `new(u64)` and `get()`. Numeric process `user_id` uses `Uid`; the principal's Tailscale string `user_id` is not misclassified as a Unix UID.
- `ClientKind`, `PrincipalKind`, `ActionKind`, `LayerKind`, `TargetKind`, `BlockedKind`: separate enums for separate meanings of `kind`, with known variants and `Unknown(String)` that preserves future wire values.

Wrappers serialize transparently to the original wire string/number. ID parsing validates the resource prefix, nonempty suffix, and absence of whitespace/control characters; it does not impose a particular UUID version. UID/GID/PID negative values are rejected when decoding. `Field<T>` has a bound-free default, so an absent optional ID does not require inventing a default ID.

Kind classification uses audited object-context signatures, **not automatic prose parsing**. New/unrecognized or ambiguous `kind` contexts fail generation for review. If an ID field changes from string to another shape, generation also fails. These are semantic extensions to the published schema, not claims that JSON Schema itself names these Rust types.

```rust
use rex_native_client::{Gid, PrincipalKind, SessionId, api};

let id = SessionId::parse("session:...")?;
let attach = api::SessionAttachRequest::new(&id);

let principal = api::ServerWhoamiResponsePrincipal::new(
    "uid 501", PrincipalKind::Peer, "unix",
).with_gid(Gid::new(20));
```

Supplying `BlockId` where `SessionId` is required, `Uid` where `Gid` is required, or `ClientKind` where `PrincipalKind` is required fails at compile time. Other identifier domains are not automatically guessed from arbitrary string names.

## Using the client

```rust
use rex_native_client::{Client, Endpoint, SessionId, api};

let client = Client::connect(Endpoint::local()?).await?;

let (version, sessions) = tokio::join!(
    client.server_version(),
    client.session_list(),
);

println!("{}", version?.rex_version);
let sessions = sessions?;

// Methods with arguments take their own generated request type.
let session_id = SessionId::parse("session:...")?;
let attach = api::SessionAttachRequest::new(&session_id);
client.session_attach(&attach).await?;

// Optional properties are set without JSON or manual Field::Missing values.
let create = api::SessionCreateRequest::new().with_label("agent-run");
// client.session_create(&create).await?; // explicitly creates a real session

client.close().await?;
```

No request construction through `serde_json::from_value` is needed. Wrong request types, missing required constructor arguments, and incorrectly typed setters fail at compile time (covered by compile-fail doctests). Struct literals and the generic `call::<Method>(&TypedRequest)` API remain available.

JSON serialization is internal wire transport or output formatting, not the normal request API. Only fields Rex explicitly declares unconstrained remain `serde_json::Value`; those positions are listed in the manifest.

### Default compatibility gate

`Client::connect`:

1. Negotiates exactly the compiled API revision with `rex.control.v1`.
2. Validates welcome protocol and message limits.
3. Retrieves the live schema/creators/version through read-only native calls.
4. Re-runs generator capability checks on the live contract.
5. Requires the live schema fingerprint and server API revision to match the pinned snapshot.

A different version string/build with the same API revision and contract can pass. A changed contract fails with a “capture, review, rebuild” error. This intentionally favors safety over permissive forward compatibility.

`connect_for_capture` is a clearly named bootstrap escape hatch without this live fingerprint gate. `call_unchecked_raw` is another explicit escape hatch; neither is silently used instead of typed validation for `call<M>`.

Schemas cannot detect everything: a server can change semantics without updating its schema, and the transport handshake/event envelopes are hand-written protocol code rather than generated from method schemas. Unknown subprotocols, unexpected welcome revisions, malformed messages, and event sequence gaps are reported. Future wire protocol changes still require implementation review.

### Ports

After attaching to the session, use a generated request:

```rust
let request = api::RexPortsRequest {
    session_id: session_id.into(),
    block_id: block_id.into(),
    args: api::RexPortsRequestArgs::new(),
};

let ports = client.terminal_ports(&request).await?;
```

### Events and concurrency

```rust
let mut events = client.subscribe(); // subscribe BEFORE attaching
// Call generated SessionAttach here, preserving reply seq if applying its snapshot.
let event = events.recv().await?;
let ports_changed = client.decode_block_event::<
    api::block_events::RexPortsChanged
>(&event)?;
```

The client is cloneable. A single dispatcher supports concurrent requests, matches out-of-order responses, and keeps events separate. `call_with_seq` exposes snapshot ordering metadata. Broadcast subscribers get an explicit lag error if they fall behind; on dispatcher shutdown the event channel closes. Unknown server events remain available as raw payloads instead of being silently discarded.

Current bounds: 128 queued commands, 128 pending requests, 1024 broadcast events, 1 MiB local WebSocket message ceiling (also honoring the server's smaller advertised limit). Typed calls default to a 15-second timeout; customize with `with_timeout`.

A timeout means **unknown execution outcome**, not “not executed”. Requests are never automatically retried. Late replies are ignored instead of being assigned to another request. Reconnect tokens are available but not included in Debug output. There is no durable event replay; reconcile explicitly after reconnect.

### Automatic reconnect (opt-in)

`Client::connect` keeps the old behavior: the first connection failure ends the client. `Client::connect_reconnecting(endpoint, ReconnectPolicy)` re-establishes the control connection in the background:

```rust
let client = Client::connect_reconnecting(Endpoint::local()?, ReconnectPolicy::default()).await?;
let mut state = client.watch_connection();
loop {
    // Read the current state first, then wait for the next change. `current` returns an owned
    // copy (the handle never exposes a lock guard you could hold across an `.await`).
    let current = state.current();
    match current {
        ConnectionState::Connected { generation, .. } => {
            // Server-side state may have changed: re-attach sessions and re-read what you
            // depend on. A new `generation` means a new connection.
        }
        ConnectionState::Reconnecting { .. } => {}
        ConnectionState::Closed(reason) => break, // terminal; `reason` says why
        _ => {} // the enum is non-exhaustive
    }
    if state.changed().await.is_err() {
        break;
    }
}
```

- The first attempt after a drop is immediate; later ones back off from `initial_delay` (default 250 ms), doubling to `max_delay` (default 10 s), for `max_attempts` attempts (default: forever). Out-of-range values are corrected: `initial_delay` is raised to at least 10 ms, `max_delay` to at least `initial_delay`, and every duration (including `keepalive`) is capped at 24 hours so that values such as `Duration::MAX` are safe.
- Backoff and the attempt count survive a connection that comes up but drops again quickly. They reset only after a connection has stayed healthy for `stable_after` (default 30 s, never less than 1 s), so a server that accepts and then hangs up is not hammered and `max_attempts` still ends the loop. With a keepalive, healthy time ends when the server last spoke, so a link that went silent and took a while to be noticed earns no credit for the silence.
- Each attempt sends the latest reconnect token (kept even if a later step of that attempt fails), and — like `connect` — verifies the live revision and schema fingerprint **before** any request is accepted. A server that speaks another revision, or answers in a way this build cannot read, stops the client at once with `ConnectionState::Closed`. A *refusal* (an API error from a verification call, a 4xx answer to the WebSocket upgrade such as bad credentials or a missing route, a schema that differs from the pinned one, or a frame that is not JSON) is tolerated for `refusal_grace` (default 30 s, and at least three tries) before the client stops, because right after a restart a gateway may answer 403 or 404 for a while and a server that is still starting can briefly report a partial set of block creators. A 5xx answer, a refused or reset connection, and a socket that closes before the welcome are treated as transient and retried without that limit, so a server that rejects your revision by simply hanging up is retried until `max_attempts` ends it; set a bound if that matters.
- A request in flight when the connection dropped fails with `Error::ConnectionLost`: its outcome is unknown and it is never retried. A request made while reconnecting fails at once with `Error::Reconnecting` and was not sent; it is never queued.
- Event sequence numbers restart on every connection, and events during an outage are lost. Every `Event` carries the `generation` of the connection it arrived on, matching `ConnectionState::Connected { generation }`, so order and de-duplicate by `(generation, seq)`. Events that arrive while a new connection is being verified are kept and delivered in order. A fresh connection must number events from 1 and without gaps, as before. Rex does not document whether a *resumed* connection restarts its numbering, so for a reconnect where the server reports `resumed: true` the first event's number is taken as the baseline, and contiguity is required from there; this keeps an unexpected numbering scheme from becoming an endless reconnect loop. Sessions are **not** re-attached for you.
- `Client::connect_for_capture` is the lenient bootstrap: a welcome whose client id is not a valid `ClientId` leaves `client_id()` empty instead of failing. `connect` and `connect_reconnecting` treat it as a protocol error on the first connection. A later reconnect is lenient too, because the id is informational and the first connection already proved this server's format; if a reconnect's welcome carries an invalid id, `client_id()` becomes empty rather than the client being closed.
- `resumed` is the server's own report that it recognised the token. What a resumed client keeps server-side is not specified in the public Rex docs beyond block ownership being returned and a dropped client being kept for up to 60 seconds, so do not assume attachments survive.
- Calls on a client that has ended fail with `Error::Closed` carrying the reason (for example that it gave up reconnecting), not a bare "dispatcher ended". `Error` is `#[non_exhaustive]`, and a failed WebSocket upgrade with a 4xx status is reported as `Error::Api` (code `upgrade_refused`) rather than `Error::Transport`.
- `watch_connection()` returns a `ConnectionWatch` (`current()`, `changed()`, `wait_for()`), not a raw `tokio` receiver, so there is no borrow guard to hold across an `.await`. The pinned schema is parsed once per process, not once per call. `Event::new` builds events for tests of your own handlers. `Reply` carries the `generation` of the connection it came from, like `Event`, so a snapshot from `call_with_seq` can be compared with queued events as `(generation, seq)`.
- `ConnectionState` is `#[non_exhaustive]`; match it with a wildcard arm. `close()` returns only after `connection_state()` reports `Closed`.
- `close()` stops reconnecting, and closing a client that has already ended (for example after it gave up) succeeds.
- A link that dies without closing, such as a sleeping laptop or a dropped NAT or VPN path, is detected by a keepalive: the client pings a link that has gone quiet (no traffic for half a `keepalive` interval, default 20 s) and skips the ping while traffic is flowing. It treats the connection as lost when nothing at all has arrived for about three intervals. A write that makes no progress counts as the same thing, so a full send buffer cannot hide a dead link: a write may take up to three intervals but at most 5 s, plus time at 50 KB/s for its size (so a 1 MiB request on a slow but moving link is not cut off). A failed connection is closed (in the background) before reconnecting rather than held open. `ReconnectPolicy::with_keepalive(None)` turns it off. It applies only to clients created with `connect_reconnecting`.
- `ReconnectPolicy` is `#[non_exhaustive]`; build it from `ReconnectPolicy::default()` with the `with_*` methods so new options do not break your code.
- The first connection is verified before the background task starts, so a failure while connecting from `connect_reconnecting` is returned as the real error rather than triggering a retry. Only an established client reconnects.

Calling `close()` affects the shared connection and all Client clones. Closing/disconnecting the client does not destroy Rex sessions or stop agents; call generated block.close/session.destroy deliberately.

## Scope / not implemented

This is a working control-client/codegen foundation, not a complete production agent runner.

Out of scope by design: the data plane. The client manages Rex through the control API only and never opens `/api/data`. That excludes terminal output and binary snapshot rendering, data-stream resume, client-side TCP forwarding, and file transfer (`rex.data.terminal.v1`, `rex.data.bytes.v1`). `data.connect` is generated like any other method, but this crate does not use the ticket it returns. The control API can still read a terminal as text (`format`) and type into it.

Not implemented:

- Re-attaching sessions after a reconnect, durable run/event database, agent semantic adapters.
- Hand-written typed server/session event enums beyond raw envelopes; block events ARE generated from creator schemas.
- Windows named-pipe transport or identity-aware SSH/Tailscale connectors.
- High-load or hostile-network hardening guarantees.

Tunnel creation/info/close request types and terminal port discovery ARE generated; a tunnel block created through them forwards nothing unless a client carries its traffic over the data plane, which this crate does not do.

The implementation does not restart/reconfigure Rex and the live tests are read-only. No agents, paid tasks, browser windows, remote connections, or new sessions are launched by its verification commands.

## Tests

Offline tests cover:

- Deterministic generation from the real snapshot.
- Validation of all available regular-method request/response examples (over 100 examples).
- Unsupported keywords/composition and unresolved references.
- Schema disappearance, field/enum naming collisions.
- Removed/changed/added methods, docs-only drift.
- Missing/null/value fidelity and required nullable fields.
- Numeric bounds including near-u64 limits and recursive anchors.
- Out-of-order concurrent replies, event delivery, sequence gaps.
- Timeout with a late reply, without retry/misrouting.
- Generator failure preserves existing output.
- CLI exit codes and explicit breaking-promotion acknowledgement.

The ignored live test verifies exact schema matching and concurrent typed server.version/session.list calls against your actual server, then closes only its own client connection.

## Source/data provenance

- Pinned snapshot captured from Rex Server API 31, commit `011a9bdf320fa186361db5cc134ff0aa5bf9bd83`.
- Wire protocol from the running server's `/llms.txt` and the [Rex API documentation](https://www.superlogical.com/rex/docs/automate/server-api).
- Snapshot capture omits runtime creator host IDs; published snapshots contain API definitions, not local machine identities.
