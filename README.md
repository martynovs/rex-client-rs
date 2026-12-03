# rex-client-rs

[![CI](https://github.com/martynovs/rex-client-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/martynovs/rex-client-rs/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A **strongly typed, async Rust client for [Rex](https://www.superlogical.com/rex)**, with a schema generator that keeps the client aligned with your server.

Generate bindings from Rex's API discovery, review compatibility changes, and rebuild. Unsupported schemas fail explicitly instead of quietly becoming untyped JSON.

> Unofficial client. The pinned snapshot targets Rex Server `1.0.0-preview.1`, API revision **31**. This is a control-client foundation, not a complete terminal renderer or agent runner.

## Highlights

- **Typed calls** — `client.server_version()`, `client.session_list()`, typed requests and fluent setters.
- **Distinct identifiers** — `SessionId`, `BlockId`, `Uid`, `Gid`, and `Pid` cannot be accidentally interchanged.
- **Domain enums** — separate client, principal, action, layer, target, and blocked kinds; unknown wire values are preserved.
- **Native transport** — async WebSocket control API over Unix sockets or HTTP(S)/WS(S) endpoints.
- **Concurrent requests** — response matching, event subscriptions, explicit timeouts, and snapshot sequence metadata.
- **Schema-driven generation** — method, flavor-option, and block-event types from the running server's discovery data.
- **Compatibility checks** — schema fingerprints, conservative drift reports, explicit promotion, and fail-closed generation.
- **Reproducible builds** — pinned schemas, offline build-time generation, checked-in API exports, and a lockfile.

## Quick start

Add the Git dependency:

```toml
[dependencies]
rex-native-client = { git = "https://github.com/martynovs/rex-client-rs" }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Connect and make strongly typed calls:

```rust
use rex_native_client::{Client, Endpoint};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::connect(Endpoint::local()?).await?;

    let (version, sessions) = tokio::join!(
        client.server_version(),
        client.session_list(),
    );

    println!("{}", version?.rex_version);
    println!("{:#?}", sessions?);

    client.close().await?;
    Ok(())
}
```

Requests with arguments have generated constructors:

```rust
use rex_native_client::{SessionId, api};

let session_id = SessionId::parse("session:...")?;
let attach = api::SessionAttachRequest::new(&session_id);
// client.session_attach(&attach).await?;

let create = api::SessionCreateRequest::new().with_label("agent-run");
// client.session_create(&create).await?;
```

Passing a block ID where a session ID is required fails at compile time. JSON serialization is an internal transport concern; normal requests do not require JSON construction. Values explicitly unconstrained by Rex's schema remain listed as opaque in the generated manifest.

## Development

Requirements: the pinned Rust toolchain, **Node.js 22+**, and the development tools pinned in `mise.toml`. See [Contributing](CONTRIBUTING.md) for setup. JavaScript tooling uses only Node's standard library; no npm install is needed.

```sh
just                 # list commands
just build           # build client and generator
just fmt             # rustfmt + item/field-attribute spacing
just generate        # regenerate the inspectable API
just ci              # lint, generated-code check, Rust + JS tests, CRAP, file-size check
```

Normal builds and offline tests do not require a running Rex server. Live commands are explicit and read-only:

```sh
just verify
just live-test
just inspect
```

## Examples

```sh
cargo run --example inspect                          # read-only: server version and sessions
cargo run --example reconnect -- 60                  # read-only: survive restarts and drops
cargo run --example events -- session:<id> 30        # attach to a session, print typed events
cargo run --example type_into_terminal -- session:<id> block:<id>   # MUTATES: types into a terminal
```

`reconnect` shows the opt-in reconnecting client and how to react to a new connection generation. `events` shows subscribing before attaching, using the attach reply's sequence number, and decoding block events into generated types. `type_into_terminal` types text into a terminal block and reads the screen back as text; it writes to a real terminal, so give it ids deliberately.

## Update to your server

```sh
just capture         # write schema/candidate.json; never replace the baseline
just schema-check    # report additions, removals, changed contracts, and revision drift
just promote         # accept compatible changes
just generate
just ci
```

Existing-contract changes or a new API revision require review and `just promote-reviewed`. Unsupported generator constructs still fail; acknowledgement never disables those checks.

`build.rs` automatically generates the compiled API from `schema/snapshot.json`. It never fetches the network. `generated/api.rs` is a reproducible, inspectable export, not a second source of truth.

## Compatibility and scope

`Client::connect` negotiates the compiled revision and verifies the live schema fingerprint before normal calls. Typed requests and responses are validated against the pinned schema. Raw calls are an explicitly named escape hatch, not an automatic fallback.

Optional fields distinguish **absent** from **present null**. Open `kind` enums retain future values as `Unknown(String)`. Semantic refinements use audited rules—not prose guessing—and new ambiguous contexts fail generation for review.

Currently implemented: the native **control API**, generated method/flavor/block-event bindings, concurrent dispatch, and compatibility tooling.

Out of scope by design: the data plane. This is a management client, so it does not open `/api/data` streams: no terminal output or binary snapshot rendering, no data-stream resume, and no TCP relay or file transfer (`rex.data.*`). Tunnel and terminal control types are generated, but creating a tunnel block alone does not forward any traffic.

Not yet implemented: Windows named pipes, or built-in SSH/Tailscale identity connectors.

Reconnecting is opt-in: `Client::connect_reconnecting` re-establishes a dropped connection, re-verifies the schema, and reports a new `generation` through `connection_state()`; it does not re-attach sessions or replay events (see the [guide](docs/generation.md)).

Control events are not durable. A request timeout has an unknown execution outcome; calls are never retried automatically. Access to Rex can execute programs as its server account, so protect your endpoint and keep authorization in your application.

## Project layout

```text
codegen/              Schema compiler, semantic refinements, drift checker
src/                  Async transport, client, ID wrappers, kind enums
schema/snapshot.json  Pinned API discovery and server version
generated/            Inspectable generated API and manifest
examples/             Strongly typed usage
tests/                Runtime, generator, transport, and compile-fail coverage
tools/                Dependency-free JavaScript formatting/codegen tooling
```

- [Generation and compatibility guide](docs/generation.md)
- [Contributing](CONTRIBUTING.md)
- [Rex API documentation](https://www.superlogical.com/rex/docs/automate/server-api)

## License

[MIT](LICENSE) © Sergey Martynov.
