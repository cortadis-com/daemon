//! Which Cortadis this build is for: production (cortadis.com, the default)
//! or development (cortadis.dev, the `dev` cargo feature).
//!
//! Everything that differs between the two lives here, so the daemon, the
//! CLI and the desktop app agree on it: binary names, the config folder
//! (and with it the socket, state, logs and worktrees), the keychain
//! service, the login service names and the server endpoints. A production
//! build has no development values compiled in at all.

/// One build flavor. [`FLAVOR`] is the one this crate was built as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flavor {
    /// "production" or "development".
    pub name: &'static str,
    /// The development build (`dev` feature).
    pub dev: bool,
    /// The daemon binary: `cortadisd`, `cortadisd-dev`.
    pub daemon_bin: &'static str,
    /// The CLI binary: `cortadis`, `cortadis-dev`.
    pub cli_bin: &'static str,
    /// Folder name under `~/.config`: `cortadis`, `cortadis-dev`.
    pub dir_name: &'static str,
    /// OS keychain service tokens are stored under.
    pub keychain_service: &'static str,
    /// launchd label and file stem of the plist.
    pub launchd_label: &'static str,
    /// systemd user unit name.
    pub systemd_unit: &'static str,
    /// Windows service name.
    pub windows_service: &'static str,
    /// Prefix of the Windows named pipe (`\\.\pipe\<prefix>-<user>`).
    pub pipe_prefix: &'static str,
    /// The web app.
    pub web_url: &'static str,
    /// The API base URL.
    pub api_url: &'static str,
    /// The realtime WebSocket URL.
    pub socket_url: &'static str,
}

/// cortadis.com.
pub const PRODUCTION: Flavor = Flavor {
    name: "production",
    dev: false,
    daemon_bin: "cortadisd",
    cli_bin: "cortadis",
    dir_name: "cortadis",
    keychain_service: "cortadis",
    launchd_label: "com.cortadis.daemon",
    systemd_unit: "cortadis-daemon.service",
    windows_service: "CortadisDaemon",
    pipe_prefix: "cortadis-daemon",
    web_url: "https://cortadis.com",
    api_url: "https://api.cortadis.com",
    socket_url: "wss://ws.cortadis.com/v1/socket",
};

/// cortadis.dev, the development environment. Only in `dev` builds.
#[cfg(feature = "dev")]
pub const DEVELOPMENT: Flavor = Flavor {
    name: "development",
    dev: true,
    daemon_bin: "cortadisd-dev",
    cli_bin: "cortadis-dev",
    dir_name: "cortadis-dev",
    keychain_service: "cortadis-dev",
    launchd_label: "com.cortadis.daemon.dev",
    systemd_unit: "cortadis-daemon-dev.service",
    windows_service: "CortadisDaemonDev",
    pipe_prefix: "cortadis-daemon-dev",
    web_url: "https://cortadis.dev",
    api_url: "https://api.cortadis.dev",
    socket_url: "wss://wss.cortadis.dev/v1/socket",
};

/// The flavor of this build.
#[cfg(not(feature = "dev"))]
pub const FLAVOR: Flavor = PRODUCTION;
/// The flavor of this build.
#[cfg(feature = "dev")]
pub const FLAVOR: Flavor = DEVELOPMENT;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(feature = "dev"))]
    #[test]
    fn production() {
        assert_eq!(FLAVOR, PRODUCTION);
        assert_eq!(FLAVOR.name, "production");
        assert_eq!(FLAVOR.daemon_bin, "cortadisd");
        assert_eq!(FLAVOR.cli_bin, "cortadis");
        assert_eq!(FLAVOR.dir_name, "cortadis");
        assert_eq!(FLAVOR.keychain_service, "cortadis");
        assert_eq!(FLAVOR.launchd_label, "com.cortadis.daemon");
        assert_eq!(FLAVOR.systemd_unit, "cortadis-daemon.service");
        assert_eq!(FLAVOR.api_url, "https://api.cortadis.com");
        assert_eq!(FLAVOR.socket_url, "wss://ws.cortadis.com/v1/socket");
        assert_eq!(FLAVOR.web_url, "https://cortadis.com");
    }

    #[cfg(feature = "dev")]
    #[test]
    fn development() {
        assert_eq!(FLAVOR, DEVELOPMENT);
        assert_eq!(FLAVOR.name, "development");
        assert_eq!(FLAVOR.daemon_bin, "cortadisd-dev");
        assert_eq!(FLAVOR.cli_bin, "cortadis-dev");
        assert_eq!(FLAVOR.dir_name, "cortadis-dev");
        assert_eq!(FLAVOR.keychain_service, "cortadis-dev");
        assert_eq!(FLAVOR.launchd_label, "com.cortadis.daemon.dev");
        assert_eq!(FLAVOR.systemd_unit, "cortadis-daemon-dev.service");
        assert_eq!(FLAVOR.api_url, "https://api.cortadis.dev");
        assert_eq!(FLAVOR.socket_url, "wss://wss.cortadis.dev/v1/socket");
        assert_eq!(FLAVOR.web_url, "https://cortadis.dev");
    }

    /// Nothing is shared between the two, and no production value points at
    /// cortadis.dev.
    #[test]
    fn production_is_cortadis_com_only() {
        let p = PRODUCTION;
        for v in [p.web_url, p.api_url, p.socket_url] {
            assert!(v.contains("cortadis.com"), "{v}");
            assert!(!v.contains("cortadis.dev"), "{v}");
        }
        #[cfg(feature = "dev")]
        {
            let d = DEVELOPMENT;
            let pairs = [
                (p.daemon_bin, d.daemon_bin),
                (p.cli_bin, d.cli_bin),
                (p.dir_name, d.dir_name),
                (p.keychain_service, d.keychain_service),
                (p.launchd_label, d.launchd_label),
                (p.systemd_unit, d.systemd_unit),
                (p.windows_service, d.windows_service),
                (p.pipe_prefix, d.pipe_prefix),
                (p.api_url, d.api_url),
                (p.socket_url, d.socket_url),
            ];
            for (a, b) in pairs {
                assert_ne!(a, b);
            }
            for v in [d.web_url, d.api_url, d.socket_url] {
                assert!(!v.contains("cortadis.com"), "{v}");
            }
        }
    }
}
