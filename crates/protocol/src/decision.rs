//! Decisions (cortadis-com/daemon#15): an agent stops and asks its owner to
//! approve a permission, answer a question, approve a plan, or pass a trust
//! gate. The daemon keeps one queue: a session waits on each decision until
//! it is answered (`decision.answer`), cancelled, or times out per the
//! agent's `decisions` policy. The first answer wins; later ones get
//! CONFLICT "already decided by X via Y" with the winning
//! [`DecisionAnswer`] as `data`.
//!
//! ACP permission requests become [`DecisionKind::Permission`] decisions
//! whose options are the harness's permission options (`allow_once`,
//! `reject_once`, ...; the kind is in each option's `description`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum DecisionKind {
    /// The harness wants to run a command, edit, push or publish.
    Permission,
    /// Multiple-choice or free-text question.
    Question,
    /// Approve, reject or change a proposed plan.
    Plan,
    /// A request from outside the owner's orgs needs approval first.
    Trust,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DecisionOption {
    /// Stable id to answer with, e.g. "allow", "deny", "a".
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct DecisionContext {
    /// Room the work came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    /// Who asked for the work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<String>,
    /// The command, diff or plan text in question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Harness-specific extras.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub extra: Value,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub id: String,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<u64>,
    pub kind: DecisionKind,
    pub prompt: String,
    #[serde(default)]
    pub options: Vec<DecisionOption>,
    /// An option id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended: Option<String>,
    /// Free text accepted as an answer.
    #[serde(default)]
    pub allow_text: bool,
    #[serde(default)]
    pub context: DecisionContext,
    /// Unix seconds.
    pub asked_at: u64,
    /// Unix seconds; what happens then follows the agent's decision policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<u64>,
}

/// How a decision was settled.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DecisionAnswer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Who answered, e.g. "owner", a member handle, or "timeout".
    pub by: String,
    /// Where from, e.g. "cli", "dashboard", "room:#acme-web", "acp".
    pub via: String,
    /// Unix seconds.
    pub at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct DecisionListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DecisionAnswerParams {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Where the answer comes from, e.g. "cli".
    pub via: String,
}
