//! `agent.exec`: run a command or an interactive shell in the agent's
//! sandbox. Output streams back on the same connection as `exec.output`
//! notifications, then one `exec.exit`. The exec is killed if the
//! connection closes.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Notification: bytes from the process.
pub const EXEC_OUTPUT: &str = "exec.output";
/// Notification: the process ended.
pub const EXEC_EXIT: &str = "exec.exit";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct ExecParams {
    pub name: String,
    /// Empty runs the user's shell.
    #[serde(default)]
    pub command: Vec<String>,
    /// Allocate a PTY (`exec -it`). Output then arrives on stream `pty`.
    #[serde(default)]
    pub tty: bool,
    #[serde(default)]
    pub rows: u16,
    #[serde(default)]
    pub cols: u16,
    /// Extra variables on top of the agent's env (e.g. TERM).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ExecStarted {
    pub exec_id: u64,
    pub pid: u32,
    /// Where the command runs.
    pub workdir: String,
    /// The sandbox it runs in: the same as the agent's sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<crate::agent::SandboxInfo>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExecStream {
    Stdout,
    Stderr,
    Pty,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ExecOutput {
    pub exec_id: u64,
    pub stream: ExecStream,
    /// Base64 (see [`crate::base64`]).
    pub data: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ExecExit {
    pub exec_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ExecInputParams {
    pub exec_id: u64,
    /// Base64 bytes for stdin (or the PTY).
    #[serde(default)]
    pub data: String,
    /// Close stdin after writing (non-PTY only).
    #[serde(default)]
    pub eof: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ExecResizeParams {
    pub exec_id: u64,
    pub rows: u16,
    pub cols: u16,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ExecKillParams {
    pub exec_id: u64,
    /// Defaults to SIGTERM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
}
