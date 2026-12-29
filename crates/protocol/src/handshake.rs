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
pub const PROTOCOL_VERSION: u32 = 1;
/// Lowest protocol version this crate still speaks.
pub const MIN_PROTOCOL_VERSION: u32 = 1;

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
    fn older_client_too_old() {
        let e = negotiate(1, 1, 2, 3).unwrap_err();
        assert!(!e.daemon_too_old());
        assert!(e.message().contains("upgrade the client"));
    }
}
