//! Event subscription on the API connection.
//!
//! `events.subscribe` returns a subscription id. Matching events then arrive
//! as `event` notifications carrying an [`EventNotification`]. No polling.

use serde::{Deserialize, Serialize};

use crate::agent::{AgentInfo, ExitInfo};
use crate::decision::{Decision, DecisionAnswer};
use crate::harness::Usage;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Topic {
    /// Daemon-wide events (shutting down).
    Daemon,
    /// Agent created, updated, removed, state changes.
    Agent,
    /// Session started, exited, output lines, shells.
    Session,
    /// Decisions waiting and answered (permissions, questions, plans, trust).
    #[serde(alias = "approval")]
    Decision,
    /// Attached sessions (protocol 5): raw ACP updates and driver changes.
    /// Only delivered to subscriptions that name it: an empty topic list
    /// does not include it.
    Attach,
}

impl Topic {
    pub const ALL: &'static [Topic] =
        &[Topic::Daemon, Topic::Agent, Topic::Session, Topic::Decision];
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
    /// Account or Cortadis link state changed (`daemon.status`).
    LinkChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<crate::daemon::Account>,
        link: crate::daemon::LinkStatus,
    },
    AgentCreated {
        agent: AgentInfo,
    },
    /// Spec or state changed (including running, queued, stopped).
    AgentUpdated {
        agent: AgentInfo,
    },
    AgentRemoved {
        name: String,
    },
    SessionStarted {
        name: String,
        session: u64,
        pid: u32,
    },
    SessionExited {
        name: String,
        exit: ExitInfo,
    },
    /// One line of the agent's session log.
    SessionOutput {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<u64>,
        stream: OutputStream,
        line: String,
        /// Streamed text that does not end a line yet (agent and thought
        /// streams). Not written to the log; the complete line follows as a
        /// non-partial event and replaces the pieces.
        #[serde(default, skip_serializing_if = "is_false")]
        partial: bool,
    },
    /// A prompt turn ended (ACP `session/prompt` returned).
    SessionTurnEnded {
        name: String,
        session: u64,
        /// ACP stop reason: end_turn, max_tokens, max_turn_requests, refusal,
        /// cancelled; or "error" when the harness failed the turn.
        stop_reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        /// The work item the turn's prompt came with (a room request or
        /// mention, from the Cortadis link). Absent for local prompts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<String>,
        /// The turn id `agent.send` returned, for turns an attached driver started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<u64>,
    },
    /// The owner opened an interactive shell in the agent's sandbox.
    ShellOpened {
        name: String,
        exec_id: u64,
    },
    ShellClosed {
        name: String,
        exec_id: u64,
    },
    DecisionRequested {
        decision: Decision,
    },
    DecisionResolved {
        id: String,
        agent: String,
        answer: DecisionAnswer,
    },
    /// One ACP `SessionUpdate` of the agent's session, as the harness sent
    /// it (redacted), or a `user_message_chunk` the daemon adds when a turn
    /// starts. Topic `attach`.
    AcpUpdate {
        name: String,
        session: u64,
        /// The running turn's id when an attached driver started it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<u64>,
        update: serde_json::Value,
    },
    /// The agent's driver changed (taken over, detached). Topic `attach`.
    DriverChanged {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        driver: Option<crate::attach::Attachment>,
    },
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    Stdout,
    Stderr,
    /// Lines the daemon writes (session started, shell opened, prompts).
    Daemon,
    /// The agent's reply text (ACP agent message chunks, joined into lines).
    Agent,
    /// The agent's reasoning (ACP thought chunks).
    Thought,
    /// Tool calls and their status.
    Tool,
    /// The agent's plan entries.
    Plan,
    /// Usage reports (context window, cost).
    Usage,
}

impl Event {
    pub fn topic(&self) -> Topic {
        match self {
            Event::DaemonShuttingDown | Event::LinkChanged { .. } => Topic::Daemon,
            Event::AgentCreated { .. }
            | Event::AgentUpdated { .. }
            | Event::AgentRemoved { .. } => Topic::Agent,
            Event::SessionStarted { .. }
            | Event::SessionExited { .. }
            | Event::SessionOutput { .. }
            | Event::SessionTurnEnded { .. }
            | Event::ShellOpened { .. }
            | Event::ShellClosed { .. } => Topic::Session,
            Event::DecisionRequested { .. } | Event::DecisionResolved { .. } => Topic::Decision,
            Event::AcpUpdate { .. } | Event::DriverChanged { .. } => Topic::Attach,
        }
    }

    /// The agent this event is about, if any.
    pub fn agent(&self) -> Option<&str> {
        match self {
            Event::DaemonShuttingDown | Event::LinkChanged { .. } => None,
            Event::AgentCreated { agent } | Event::AgentUpdated { agent } => Some(&agent.spec.name),
            Event::AgentRemoved { name }
            | Event::SessionStarted { name, .. }
            | Event::SessionExited { name, .. }
            | Event::SessionOutput { name, .. }
            | Event::SessionTurnEnded { name, .. }
            | Event::ShellOpened { name, .. }
            | Event::ShellClosed { name, .. }
            | Event::AcpUpdate { name, .. }
            | Event::DriverChanged { name, .. } => Some(name),
            Event::DecisionRequested { decision } => Some(&decision.agent),
            Event::DecisionResolved { agent, .. } => Some(agent),
        }
    }
}
