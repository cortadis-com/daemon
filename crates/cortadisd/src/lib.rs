//! The Cortadis daemon as a library, so tests can reach its parts.

pub mod acp;
#[cfg(unix)]
pub mod acp_proxy;
pub mod agents;
pub mod api;
pub mod ask;
pub mod attach;
pub mod config;
pub mod credentials;
pub mod daemon;
pub mod decisions;
pub mod exec;
pub mod gitguard;
pub mod harness;
pub mod link;
pub mod lock;
pub mod logging;
pub mod mcp;
pub mod modes;
pub mod remote;
pub mod sandbox;
pub mod secrets;
pub mod server;
pub mod service;
pub mod session;
pub mod transcript;
pub mod transport;
pub mod trust;
