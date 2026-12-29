//! Attaching to a running agent's session (protocol 5): how editors
//! (Zed, T3 Code) and the desktop app follow and drive an agent through the
//! daemon's ACP proxy (`cortadisd acp`).
//!
//! - `agent.attach` subscribes the connection to the agent's live session:
//!   raw ACP `session/update` payloads (`Event::AcpUpdate`), turns, decisions
//!   and driver changes, and returns recent updates to replay.
//! - One driver at a time. The first connection to attach drives; later ones
//!   watch read only until they attach again with `take_over`. A watcher's
//!   `agent.send`, `agent.prompt` and `agent.cancel` get `NOT_DRIVER`.
//!   When the driver detaches (or its connection closes) the lock is free
//!   and the next `agent.send` from an attached connection claims it.
//! - `agent.send` starts a turn as the driver and never starts, stops or
//!   creates an agent: a stopped agent answers `NOT_RUNNING`. Prompts from
//!   rooms and the CLI keep arriving and queue behind the driver's turn.
//! - `agent.release` gives up the driver lock and keeps watching.
//! - Detaching (or closing the connection) leaves the agent running.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::AgentInfo;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Driver,
    Watcher,
}

/// A connection attached as the driver.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    /// Unique per attached connection; compare with [`AttachResult::attachment`].
    pub id: u64,
    /// The client's name from `agent.attach`, e.g. "Zed".
    pub client: String,
    /// Unix seconds.
    pub since: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AttachParams {
    pub name: String,
    /// Shown to other clients, e.g. "Zed" or "T3 Code".
    pub client: String,
    /// Become the driver even if another connection drives.
    #[serde(default)]
    pub take_over: bool,
    /// Return recent updates to replay (default true).
    #[serde(default = "yes")]
    pub history: bool,
}

fn yes() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AttachResult {
    pub agent: AgentInfo,
    pub role: Role,
    /// This connection's attachment id.
    pub attachment: u64,
    /// Who drives now (this connection when `role` is driver).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<Attachment>,
    /// Recent ACP `SessionUpdate` objects of the agent's session, oldest
    /// first, with streamed text chunks joined. Bounded in size.
    #[serde(default)]
    pub history: Vec<Value>,
    /// The subscription the attached events arrive on.
    pub subscription: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DetachParams {
    pub name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SendParams {
    pub name: String,
    /// ACP `ContentBlock`s, passed to the harness as they are.
    pub prompt: Vec<Value>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SendResult {
    /// The turn's id; `SessionTurnEnded` and `AcpUpdate` carry it.
    pub turn: u64,
    /// Turns ahead of this one (running or queued).
    pub ahead: u32,
}
