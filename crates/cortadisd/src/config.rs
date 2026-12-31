//! `daemon.toml`. Every key is optional.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

#[derive(Deserialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Rotate `daemon.log` when it reaches this size.
    pub log_max_bytes: u64,
    /// Rotated files kept next to `daemon.log`.
    pub log_files: u32,
    /// "info" by default; `CORTADIS_LOG` overrides.
    pub log_level: String,
    /// "os" (system keychain) or "memory" (tests). `CORTADIS_KEYCHAIN` overrides.
    pub keychain: String,
    /// Name of this machine; defaults to the hostname.
    pub machine: Option<String>,
    /// Max agents running at once; defaults from cores and memory.
    pub max_running: Option<u32>,
    /// First automatic restart delay; doubles per restart up to the max.
    pub restart_backoff_ms: u64,
    pub restart_backoff_max_ms: u64,
    /// How long a harness gets after SIGTERM before SIGKILL.
    pub stop_grace_ms: u64,
    /// Size cap for each agent's session log (one rotated file kept).
    pub agent_log_max_bytes: u64,
    /// Override or add harnesses: `[harnesses.gemini] command = ["gemini", "--experimental-acp"]`.
    /// The command must speak ACP on stdio.
    pub harnesses: BTreeMap<String, HarnessConfig>,
    /// The Cortadis link: `[cortadis] api_url = "https://api.cortadis.com"`.
    pub cortadis: LinkConfig,
}

/// `[cortadis]`: where the link connects and how it paces itself.
#[derive(Deserialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct LinkConfig {
    /// Off keeps the daemon local. `CORTADIS_LINK=off` overrides.
    pub enabled: bool,
    /// The REST API; defaults to https://api.cortadis.com.
    pub api_url: Option<String>,
    /// The socket; defaults to the one that goes with `api_url`.
    pub socket_url: Option<String>,
    /// Seconds between heartbeats; never less than 30.
    pub heartbeat_secs: u64,
    /// Reconnect backoff: the first wait's cap, doubling up to the max.
    pub reconnect_min_ms: u64,
    pub reconnect_max_ms: u64,
}

impl Default for LinkConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            api_url: None,
            socket_url: None,
            heartbeat_secs: 30,
            reconnect_min_ms: 1000,
            reconnect_max_ms: 300_000,
        }
    }
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessConfig {
    /// The ACP agent command for sessions.
    pub command: Option<Vec<String>>,
    /// Replace the built-in version matrix for this harness: `">=1.0.0, <2.0.0"`.
    pub supported_versions: Option<String>,
    /// `false` refuses new sessions on this harness (`harness.set`).
    pub enabled: Option<bool>,
    /// The variable sandboxed sessions get the token stored with
    /// `harness.login` in. Built in for claude-code and codex.
    pub token_env: Option<String>,
}

impl HarnessConfig {
    /// Sets a command or a matrix (more than `enabled`).
    pub fn overrides(&self) -> bool {
        self.command.is_some() || self.supported_versions.is_some()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            log_max_bytes: 5 * 1024 * 1024,
            log_files: 3,
            log_level: "info".into(),
            keychain: "os".into(),
            machine: None,
            max_running: None,
            restart_backoff_ms: 1000,
            restart_backoff_max_ms: 60_000,
            stop_grace_ms: 5000,
            agent_log_max_bytes: 2 * 1024 * 1024,
            harnesses: BTreeMap::new(),
            cortadis: LinkConfig::default(),
        }
    }
}

impl Config {
    /// Load `path`, or defaults if it does not exist.
    pub fn load(path: &Path) -> Result<Self, String> {
        let mut cfg = match std::fs::read_to_string(path) {
            Ok(s) => {
                toml::from_str::<Config>(&s).map_err(|e| format!("{}: {e}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        use cortadis_daemon_protocol::paths::{self, pick};
        let defaults = Config::default();
        cfg.log_level = pick(
            None,
            paths::env_str(paths::ENV_LOG),
            Some(cfg.log_level),
            None,
            defaults.log_level,
        );
        cfg.keychain = pick(
            None,
            paths::env_str(paths::ENV_KEYCHAIN),
            Some(cfg.keychain),
            None,
            defaults.keychain,
        );
        if cfg.log_max_bytes < 4096 {
            return Err("log_max_bytes must be at least 4096".into());
        }
        if cfg.max_running == Some(0) {
            return Err("max_running must be at least 1".into());
        }
        if cfg
            .harnesses
            .values()
            .any(|h| h.command.as_ref().is_some_and(|c| c.is_empty()))
        {
            return Err("harness command must not be empty".into());
        }
        Ok(cfg)
    }

    /// Harnesses turned off with `enabled = false`.
    pub fn disabled(&self) -> std::collections::BTreeSet<String> {
        self.harnesses
            .iter()
            .filter(|(_, h)| h.enabled == Some(false))
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// `max_running`, or one agent per core, at most one per GB of memory.
    pub fn max_running(&self) -> u32 {
        self.max_running.unwrap_or_else(|| {
            let cores = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
            let gb = memory_bytes().map_or(u32::MAX, |b| (b >> 30) as u32);
            cores.min(gb).max(1)
        })
    }
}

#[cfg(unix)]
fn memory_bytes() -> Option<u64> {
    // SAFETY: sysconf has no preconditions.
    let (pages, size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    (pages > 0 && size > 0).then(|| pages as u64 * size as u64)
}

#[cfg(not(unix))]
fn memory_bytes() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_defaults() {
        let c: Config = toml::from_str("log_files = 5").unwrap();
        assert_eq!(c.log_files, 5);
        assert_eq!(c.log_max_bytes, 5 * 1024 * 1024);
        assert!(toml::from_str::<Config>("nope = 1").is_err());
        let c: Config = toml::from_str("[harnesses.fake]\ncommand = [\"/bin/sh\", \"x\"]").unwrap();
        assert_eq!(c.harnesses["fake"].command.as_ref().unwrap().len(), 2);
        assert!(Config::default().max_running() >= 1);
        let c: Config = toml::from_str("[harnesses.codex]\nenabled = false").unwrap();
        assert!(c.disabled().contains("codex"));
        assert!(!c.harnesses["codex"].overrides());
    }
}
