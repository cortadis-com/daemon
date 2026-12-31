//! `daemon.*` result types.

use serde::{Deserialize, Serialize};

use crate::flavor::FLAVOR;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DaemonVersion {
    pub version: String,
    pub protocol_version: u32,
    pub min_protocol_version: u32,
}

/// Who the daemon is signed in as, on which server.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct Account {
    /// Handle without the leading `@`. Empty when the credentials file has none.
    pub handle: String,
    /// The server the user sees: `cortadis.com`, `localhost`, or the API host.
    pub server: String,
}

/// Whether the Cortadis socket is up.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    Connected,
    Reconnecting,
    #[default]
    Offline,
    SignedOut,
}

/// Why the link is signed out.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SignOutReason {
    Expired,
    Revoked,
}

/// The Cortadis link as every surface reads it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct LinkStatus {
    pub state: LinkState,
    /// Unix seconds when this state began.
    pub since: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<SignOutReason>,
}

impl LinkStatus {
    /// The line surfaces show when signed out, flavor-aware (`cortadis-dev login`).
    pub fn signed_out_message(&self) -> String {
        let login = format!("run {} login", FLAVOR.cli_bin);
        match self.reason {
            Some(SignOutReason::Revoked) => format!("your sign-in was revoked, {login}"),
            Some(SignOutReason::Expired) => format!("your sign-in expired, {login}"),
            None => format!("not signed in, {login}"),
        }
    }
}

impl Account {
    /// `signed in as @handle on server`.
    pub fn line(&self) -> String {
        if self.handle.is_empty() {
            format!("signed in on {}", self.server)
        } else {
            format!("signed in as @{} on {}", self.handle, self.server)
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DaemonStatus {
    pub pid: u32,
    pub version: String,
    /// Version negotiated on this connection.
    pub protocol_version: u32,
    /// Unix seconds.
    pub started_at: u64,
    pub uptime_secs: u64,
    pub socket: String,
    pub config_dir: String,
    /// Name this daemon uses for its machine (agents are bound to it).
    pub machine: String,
    pub agents_total: u32,
    pub agents_running: u32,
    pub agents_queued: u32,
    pub max_running: u32,
    /// Which secret store backs tokens ("os" or "memory").
    pub keychain: String,
    /// Who the daemon acts as. Absent when the link is off or nobody is signed in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<Account>,
    /// Socket and sign-in state. Defaults keep older daemons readable.
    #[serde(default)]
    pub link: LinkStatus,
}
