//! The per-user login service (cortadis-com/daemon#10): a launchd
//! LaunchAgent on macOS, a systemd user unit on Linux, a per-user service on
//! Windows. `service.install`, `service.uninstall` and `service.status` over
//! the API; the daemon binary has the same as `cortadisd service ...` for
//! when no daemon is running yet.

use serde::{Deserialize, Serialize};

/// launchd label and file stem of the plist (per [`crate::flavor`]).
pub const LAUNCHD_LABEL: &str = crate::FLAVOR.launchd_label;
/// systemd user unit name.
pub const SYSTEMD_UNIT: &str = crate::FLAVOR.systemd_unit;
/// Windows service name.
pub const WINDOWS_SERVICE: &str = crate::FLAVOR.windows_service;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ServiceManager {
    Launchd,
    Systemd,
    Windows,
}

impl ServiceManager {
    pub fn as_str(self) -> &'static str {
        match self {
            ServiceManager::Launchd => "launchd",
            ServiceManager::Systemd => "systemd",
            ServiceManager::Windows => "windows",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ServiceStatus {
    pub manager: ServiceManager,
    /// launchd label or systemd unit name.
    pub name: String,
    /// The plist or unit file.
    pub unit_path: String,
    /// The unit file exists.
    pub installed: bool,
    /// The service manager knows the job (loaded / enabled).
    pub loaded: bool,
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The daemon binary the unit starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe: Option<String>,
    /// Where the service's own stdout and stderr go (daemon logs stay in `logs/daemon.log`).
    pub log_path: String,
    /// Anything worth telling the user, e.g. "takes effect on the next restart".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct UninstallParams {
    /// Also delete all daemon data for this flavor.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wipe: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct InstallParams {
    /// Daemon binary for the unit to start. Defaults to the running daemon's own path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe: Option<String>,
}
