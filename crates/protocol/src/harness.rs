//! Harnesses (cortadis-com/daemon#5): what the daemon knows about each agent
//! harness on this machine. `harness.list` reports every known harness,
//! installed or not, with an install link.

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct HarnessListParams {
    /// Also start each installed ACP harness briefly to ask whether it is
    /// signed in (`auth/status`). Off by default: detection then only looks
    /// at PATH and `--version`.
    #[serde(default)]
    pub probe: bool,
}

fn yes() -> bool {
    true
}

/// `harness.set`: change a harness's settings in `daemon.toml`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HarnessSetParams {
    pub name: String,
    /// Allow or refuse new sessions on this harness. Running sessions keep going.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

/// `harness.login`: store the sign-in token sandboxed sessions of this
/// harness get (`claude setup-token` for Claude Code, an API key for Codex).
/// Kept in the daemon's keychain entry; never logged or returned.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct HarnessLoginParams {
    pub name: String,
    pub token: String,
}

impl std::fmt::Debug for HarnessLoginParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HarnessLoginParams")
            .field("name", &self.name)
            .field("token", &"[redacted]")
            .finish()
    }
}

/// `harness.logout`: forget the stored token.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HarnessNameParams {
    pub name: String,
}

/// How the daemon talks to a harness.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HarnessProtocol {
    /// Agent Client Protocol over stdio (natively or through a shim).
    Acp,
    /// No adapter in this daemon yet (cortadis-com/daemon#12).
    None,
}

/// Where the installed version sits against the matrix shipped with the daemon.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VersionSupport {
    Supported,
    /// Older than the matrix: update the harness.
    TooOld,
    /// Newer than the matrix: agents on it pause until the daemon catches up.
    TooNew,
    /// Version not known, or no matrix entry; nothing is paused.
    Unknown,
}

/// What a harness can do, from its ACP `initialize` answer.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct HarnessCapabilities {
    /// `session/load` (resume with history replay).
    #[serde(default)]
    pub load_session: bool,
    /// `session/resume` (resume without replay).
    #[serde(default)]
    pub resume_session: bool,
    #[serde(default)]
    pub images: bool,
    /// Reports its sign-in state (`auth/status`).
    #[serde(default)]
    pub auth_status: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HarnessInfo {
    /// Name used in agent specs, e.g. "claude-code".
    pub name: String,
    pub display_name: String,
    pub protocol: HarnessProtocol,
    /// The harness's own CLI, e.g. "claude".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<String>,
    /// The command the daemon starts for a session (the ACP agent or shim).
    pub command: Vec<String>,
    /// The CLI (or, for a configured harness, the command) is on PATH.
    pub installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_version: Option<String>,
    /// The session command is on PATH, so agents can run.
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_path: Option<String>,
    /// Version of the session command (the shim), checked against the matrix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub support: VersionSupport,
    /// The matrix range, e.g. ">=2.0.0, <3.0.0".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_versions: Option<String>,
    /// None when not knowable (not probed, or the harness does not say).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_in: Option<bool>,
    /// Set when probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<HarnessCapabilities>,
    pub install_url: String,
    /// How to install the session command, e.g. an npm command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_hint: Option<String>,
    /// Set in `daemon.toml` rather than built in.
    #[serde(default)]
    pub configured: bool,
    /// Agents may run on it. `harness.set` (or `enabled = false` under
    /// `[harnesses.<name>]` in `daemon.toml`) turns it off.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// The variable sandboxed sessions get the stored token in, e.g.
    /// `CLAUDE_CODE_OAUTH_TOKEN`. None when the harness takes no token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
    /// A token is stored (`harness.login`). Sandboxed sessions need one.
    #[serde(default)]
    pub token_stored: bool,
    /// Anything the user should know (why it is not ready, probe errors).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Usage a harness reported for a session (unknown stays unknown).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Usage {
    /// Context window tokens in use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_size: Option<u64>,
    /// Cumulative cost, if the harness reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Prompt turns finished in this session.
    #[serde(default)]
    pub turns: u32,
}
