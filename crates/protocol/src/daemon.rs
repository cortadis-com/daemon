//! `daemon.*` result types.

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DaemonVersion {
    pub version: String,
    pub protocol_version: u32,
    pub min_protocol_version: u32,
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
}
