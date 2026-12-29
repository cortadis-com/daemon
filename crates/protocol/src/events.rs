//! Event subscription on the API connection.
//!
//! `events.subscribe` returns a subscription id. Matching events then arrive
//! as `event` notifications carrying an [`EventNotification`]. No polling.

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Topic {
    /// Daemon-wide events (shutting down).
    Daemon,
    /// Agent created, updated, removed, state changes.
    Agent,
    /// Session started, exited, output lines, shells.
    Session,
    /// Approval requests and answers.
    Approval,
}

impl Topic {
    pub const ALL: &'static [Topic] =
        &[Topic::Daemon, Topic::Agent, Topic::Session, Topic::Approval];
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct SubscribeParams {
    /// Empty means every topic.
    #[serde(default)]
    pub topics: Vec<Topic>,
    /// Only events about this agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SubscribeResult {
    pub subscription: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct UnsubscribeParams {
    pub subscription: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct EventNotification {
    pub subscription: u64,
    pub event: Event,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    DaemonShuttingDown,
}

impl Event {
    pub fn topic(&self) -> Topic {
        match self {
            Event::DaemonShuttingDown => Topic::Daemon,
        }
    }

    /// The agent this event is about, if any.
    pub fn agent(&self) -> Option<&str> {
        match self {
            Event::DaemonShuttingDown => None,
        }
    }
}
