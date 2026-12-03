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

pub mod api;

mod client;

mod connection;

mod discovery;

mod endpoint;

mod ids;

mod kinds;

mod wire;

pub use client::{
    Client, ConnectionState, ConnectionWatch, Error, Event, ReconnectPolicy, Reply, Result,
};
pub use discovery::capture;
pub use endpoint::Endpoint;
pub use ids::{BlockId, ClientId, Gid, IdError, Pid, ReconnectToken, SessionId, Uid};
pub use kinds::{
    ActionKind, BlockedKind, ClientKind, LayerKind, PrincipalKind, TargetKind, TerminalFormat,
};
pub use wire::{BlockEvent, False, Field, Flavor, Integer, Method, SNAPSHOT, required};
