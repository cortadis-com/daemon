//! Versioned handshake.
//!
//! The first request on every connection is `daemon.hello` with the range of
//! protocol versions the client speaks. The daemon answers with the highest
//! version both sides speak, or with `VERSION_UNSUPPORTED` and a
//! [`VersionMismatch`] saying which side has to upgrade.
//!
//! - Newer client, older daemon: if the client still speaks the daemon's
//!   version (its `min_protocol_version` is low enough) the daemon picks that
//!   version and the client limits itself to it. Otherwise "upgrade the daemon".
//! - Older client, newer daemon: same rule from the other side; the daemon
//!   keeps serving old versions down to [`MIN_PROTOCOL_VERSION`], below that
//!   the client is told to upgrade.

use serde::{Deserialize, Serialize};

/// Highest protocol version this crate speaks.
///
/// 2: new enum variants (agent state and exit reason `paused`, output
/// streams `agent` / `thought` / `tool` / `plan` / `usage`, turn and
/// decision events), the `permissions` spec field, `harness.set`.
///
/// 3: tier 2 isolation: the `vm_backend` spec field and `container` /
/// `image` in `SandboxInfo`. Additive: version 2 clients ignore them.
///
/// 4: `harness.login` / `harness.logout`, `token_env` / `token_stored` in
/// `HarnessInfo`, `host:port` entries in `network_allow`, and the error
/// codes `HARNESS_NOT_SIGNED_IN` and `GIT_CONFIG_CHANGED`. Additive.
///
/// 5: attaching to a running agent (`agent.attach`, `agent.detach`,
/// `agent.send`, see [`crate::attach`]), the `attach` event topic with
/// `acp_update` and `driver_changed` (delivered only to subscriptions that
/// name the topic, so older clients never see them), `turn` on
/// `session_turn_ended`, `acp_tool_call` in permission decisions' `extra`,
/// and the error code `NOT_DRIVER`. Additive.
///
/// 6: `notes` in `AgentInfo`. Additive.
///
/// 7: one agent concept: `cortadis` (the linked Cortadis agent) in
/// `AgentInfo`, `move_here` on `agent.create`, `retire` on `agent.rm`, the
/// `agent.directory` method, and the error codes `NOT_SIGNED_IN` and
/// `REMOTE_FAILED`. Additive.
///
/// 8: `agent.release` (stop driving, keep watching), and the harness's own
/// `available_commands_update` in `acp_update` events and attach replays.
/// Additive.
///
/// 9: `agent.git_diff` and `agent.trust_git` (review and accept a git-guard
/// change). Additive.
///
/// 10: `account` and `link` on `daemon.status`, and the `link_changed`
/// daemon event. Additive.
pub const PROTOCOL_VERSION: u32 = 10;
/// Lowest protocol version this crate still speaks.
///
/// 2: the daemon sends the version 2 shapes on every connection, and a
/// version 1 client fails to decode the new enum variants, so it is told
/// to upgrade at the handshake instead of breaking mid-stream. Versions 3
/// to 10 only add fields and methods, which version 2 clients skip.
pub const MIN_PROTOCOL_VERSION: u32 = 2;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HelloParams {
    /// Free-form client name and version, for logs (e.g. "cortadis-cli 0.4.0").
    pub client: String,
    /// Highest version the client speaks.
    pub protocol_version: u32,
    /// Lowest version the client speaks.
    pub min_protocol_version: u32,
}

impl HelloParams {
    /// Hello for this crate's version range.
    pub fn new(client: impl Into<String>) -> Self {
        Self {
            client: client.into(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HelloResult {
    /// The version used for the rest of this connection.
    pub protocol_version: u32,
    pub min_protocol_version: u32,
    pub max_protocol_version: u32,
    pub daemon_version: String,
    pub pid: u32,
}

/// Sent as `data` with `VERSION_UNSUPPORTED`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct VersionMismatch {
    pub client_min: u32,
    pub client_max: u32,
    pub daemon_min: u32,
    pub daemon_max: u32,
}

impl VersionMismatch {
    /// True when the daemon is the side that is too old.
    pub fn daemon_too_old(&self) -> bool {
        self.client_min > self.daemon_max
    }

    pub fn message(&self) -> String {
        if self.daemon_too_old() {
            format!(
                "daemon is too old: it speaks protocol {}..{}, client needs {}..{}; upgrade the daemon",
                self.daemon_min, self.daemon_max, self.client_min, self.client_max
            )
        } else {
            format!(
                "client is too old: it speaks protocol {}..{}, daemon needs {}..{}; upgrade the client",
                self.client_min, self.client_max, self.daemon_min, self.daemon_max
            )
        }
    }
}

/// Pick the highest version in both ranges.
pub fn negotiate(
    client_min: u32,
    client_max: u32,
    daemon_min: u32,
    daemon_max: u32,
) -> Result<u32, VersionMismatch> {
    let v = client_max.min(daemon_max);
    if client_min <= client_max && v >= client_min.max(daemon_min) {
        Ok(v)
    } else {
        Err(VersionMismatch {
            client_min,
            client_max,
            daemon_min,
            daemon_max,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_version() {
        assert_eq!(negotiate(1, 1, 1, 1), Ok(1));
    }

    #[test]
    fn newer_client_compatible_subset() {
        assert_eq!(negotiate(1, 3, 1, 2), Ok(2));
    }

    #[test]
    fn newer_client_needs_newer_daemon() {
        let e = negotiate(3, 4, 1, 2).unwrap_err();
        assert!(e.daemon_too_old());
        assert!(e.message().contains("upgrade the daemon"));
    }

    #[test]
    fn older_client_still_served() {
        assert_eq!(negotiate(1, 2, 1, 5), Ok(2));
    }

    #[test]
    fn current_range() {
        assert_eq!((MIN_PROTOCOL_VERSION, PROTOCOL_VERSION), (2, 10));
        // A version 1 client (before paused states and ACP streams) is told to upgrade.
        let e = negotiate(1, 1, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION).unwrap_err();
        assert!(!e.daemon_too_old());
        assert!(e.message().contains("upgrade the client"));
        // And a client of this crate refuses a version 1 daemon.
        let e = negotiate(MIN_PROTOCOL_VERSION, PROTOCOL_VERSION, 1, 1).unwrap_err();
        assert!(e.daemon_too_old());
        assert_eq!(
            negotiate(1, 2, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION),
            Ok(2)
        );
    }

    #[test]
    fn older_client_too_old() {
        let e = negotiate(1, 1, 2, 3).unwrap_err();
        assert!(!e.daemon_too_old());
        assert!(e.message().contains("upgrade the client"));
    }

    /// The crate's version is `0.N.x` where `N` is [`PROTOCOL_VERSION`] (see
    /// the crate README). This fails the build if someone bumps
    /// `PROTOCOL_VERSION` without also bumping the crate's minor version in
    /// `Cargo.toml` (a new `0.(N+1).0`), or vice versa.
    #[test]
    fn crate_version_matches_protocol_version() {
        let major: u32 = env!("CARGO_PKG_VERSION_MAJOR").parse().unwrap();
        let minor: u32 = env!("CARGO_PKG_VERSION_MINOR").parse().unwrap();
        assert_eq!(
            major, 0,
            "cortadis-daemon-protocol is still pre-1.0: version must be 0.N.x"
        );
        assert_eq!(
            minor, PROTOCOL_VERSION,
            "crate version is 0.{minor}.x but PROTOCOL_VERSION is {PROTOCOL_VERSION}: \
             bump the crate's minor version in crates/protocol/Cargo.toml (and the workspace \
             dependency line in the root Cargo.toml) to 0.{PROTOCOL_VERSION}.0, or revert the \
             PROTOCOL_VERSION change"
        );
    }
}
