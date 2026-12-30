//! Credentials on disk: the person's session token and minted agent tokens, keyed by
//! agent handle. One TOML file in the OS config dir, readable only by its owner.
//!
//! The production `cortadis` and the development `cortadis-dev` keep separate folders
//! (`dev.cortadis` and `dev.cortadis-dev`), so a dev login never sits next to a
//! production one. Production keeps the folder it always had, so existing sign-ins stay.

use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The folder name under the OS config dir. Unchanged for production.
#[cfg(not(feature = "dev"))]
const DIR: &str = "dev.cortadis";
#[cfg(feature = "dev")]
const DIR: &str = "dev.cortadis-dev";
const FILE: &str = "credentials.toml";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Credentials {
    /// The person's session token from `cortadis login`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// The person's handle, without the `@`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    /// Agent tokens by handle (`@owner/name`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agents: BTreeMap<String, AgentCredential>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentCredential {
    pub id: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_id: Option<String>,
}

/// Where Cortadis keeps its files: `CORTADIS_CONFIG_DIR` when set, else
/// `~/Library/Application Support/dev.cortadis` on macOS (`dev.cortadis-dev` for
/// `cortadis-dev`). Credentials inside are per server either way (see [`path_for`]).
pub fn config_dir() -> anyhow::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("CORTADIS_CONFIG_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let base = dirs::config_dir().context("no config directory for this user")?;
    Ok(base.join(DIR))
}

/// The credentials for one server. Tokens only work on the server that issued them, so
/// each server keeps its own file: a local API keeps the original `credentials.toml`,
/// any other one `servers/<host>.toml`.
pub fn path_for(api_url: &str) -> anyhow::Result<PathBuf> {
    let dir = config_dir()?;
    if crate::status::is_dev(api_url) {
        return Ok(dir.join(FILE));
    }
    Ok(dir
        .join("servers")
        .join(format!("{}.toml", server_key(api_url))))
}

/// `https://api.cortadis.com` -> `api.cortadis.com`; a port stays, as `host_8443`.
fn server_key(api_url: &str) -> String {
    let host = api_url.split("://").nth(1).unwrap_or(api_url);
    let host = host.split(['/', '?']).next().unwrap_or_default();
    host.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

impl Credentials {
    /// Empty when the file doesn't exist yet.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(raw) => toml::from_str(&raw).with_context(|| format!("reading {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        write_private(path, toml::to_string(self)?.as_bytes())
    }
}

/// Write a file only its owner can read (0600), in a directory only its owner can enter.
/// The mode is set on the open file too, so an older file with wider permissions is
/// tightened.
pub fn write_private(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("writing {}", path.display()))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(contents)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cortadis-cli-{}", ulid::Ulid::new()));
        dir.join(name)
    }

    #[test]
    fn saved_file_is_owner_only_and_round_trips() {
        let path = scratch(FILE);
        let mut creds = Credentials {
            token: Some("ses-token".into()),
            handle: Some("ada".into()),
            ..Default::default()
        };
        creds.agents.insert(
            "@ada/cc".into(),
            AgentCredential {
                id: "ag_1".into(),
                token: "agent-token".into(),
                token_id: Some("tok_1".into()),
            },
        );
        creds.save(&path).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);
        assert_eq!(Credentials::load(&path).unwrap(), creds);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn saving_tightens_an_existing_wide_open_file() {
        let path = scratch(FILE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        Credentials::default().save(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn missing_file_loads_empty() {
        let path = scratch(FILE);
        assert_eq!(Credentials::load(&path).unwrap(), Credentials::default());
    }

    /// Production keeps its original folder (existing sign-ins stay); the development
    /// build has its own.
    #[test]
    fn folder_per_flavor() {
        let want = if cfg!(feature = "dev") {
            "dev.cortadis-dev"
        } else {
            "dev.cortadis"
        };
        assert_eq!(DIR, want);
        if std::env::var_os("CORTADIS_CONFIG_DIR").is_none() {
            assert_eq!(config_dir().unwrap().file_name().unwrap(), want);
        }
        // Inside it, each server still has its own file.
        let api = cortadis_daemon_protocol::FLAVOR.api_url;
        let path = path_for(api).unwrap();
        let host = if cfg!(feature = "dev") {
            "api.cortadis.dev.toml"
        } else {
            "api.cortadis.com.toml"
        };
        assert!(
            path.ends_with(format!("servers/{host}")),
            "{}",
            path.display()
        );
    }

    #[test]
    fn each_server_keeps_its_own_file() {
        assert_eq!(
            super::server_key("https://api.cortadis.com"),
            "api.cortadis.com"
        );
        assert_eq!(
            super::server_key("https://api.cortadis.dev/"),
            "api.cortadis.dev"
        );
        assert_eq!(super::server_key("http://10.0.0.5:8443"), "10.0.0.5_8443");
    }
}
