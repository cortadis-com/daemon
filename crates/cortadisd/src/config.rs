//! `daemon.toml`. Every key is optional.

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
}

impl Default for Config {
    fn default() -> Self {
        Self {
            log_max_bytes: 5 * 1024 * 1024,
            log_files: 3,
            log_level: "info".into(),
            keychain: "os".into(),
            machine: None,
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
        if let Ok(v) = std::env::var("CORTADIS_LOG") {
            cfg.log_level = v;
        }
        if let Ok(v) = std::env::var("CORTADIS_KEYCHAIN") {
            cfg.keychain = v;
        }
        if cfg.log_max_bytes < 4096 {
            return Err("log_max_bytes must be at least 4096".into());
        }
        Ok(cfg)
    }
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
    }
}
