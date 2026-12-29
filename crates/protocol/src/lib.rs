//! Local API types for the Cortadis daemon.
//!
//! The daemon serves JSON-RPC 2.0 over a Unix socket (mode 0600), one JSON
//! object per line. The first request on a connection must be `daemon.hello`
//! (see [`handshake`]). After that a client may call any method in
//! [`methods`] and subscribe to events on the same connection.
//!
//! This crate is shared by the daemon, the `cortadis` CLI and the desktop
//! app. It depends only on serde and serde_json (plus `dirs` with the default
//! `paths` feature).

pub mod agent;
pub mod attach;
pub mod base64;
pub mod daemon;
pub mod decision;
pub mod events;
pub mod exec;
pub mod flavor;
pub mod handshake;
pub mod harness;
pub mod methods;
#[cfg(feature = "paths")]
pub mod paths;
pub mod rpc;
pub mod service;
pub mod transcript;

#[cfg(unix)]
pub mod client;

pub use flavor::{FLAVOR, Flavor};
pub use handshake::{MIN_PROTOCOL_VERSION, PROTOCOL_VERSION};
pub use methods::Method;
pub use rpc::{Id, Notification, Request, Response, RpcError};
