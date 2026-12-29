//! Where the daemon keeps its files and its socket.
//!
//! Everything lives in one folder: `$CORTADIS_HOME`, else
//! `$XDG_CONFIG_HOME/cortadis`, else `~/.config/cortadis` on Unix and the
//! platform config dir on Windows. `$CORTADIS_SOCKET` overrides the socket.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    pub root: PathBuf,
    /// Unix socket path, or the named pipe name on Windows.
    pub socket: PathBuf,
}

impl Paths {
    /// Resolve from the environment.
    pub fn from_env() -> Option<Self> {
        let root = match std::env::var_os("CORTADIS_HOME") {
            Some(p) if !p.is_empty() => PathBuf::from(p),
            _ => default_root()?,
        };
        let mut paths = Self::at(root);
        if let Some(s) = std::env::var_os("CORTADIS_SOCKET").filter(|s| !s.is_empty()) {
            paths.socket = PathBuf::from(s);
        }
        Some(paths)
    }

    /// Paths rooted at `root`, with the default socket location.
    pub fn at(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let socket = default_socket(&root);
        Self { root, socket }
    }

    /// `daemon.toml`
    pub fn config_file(&self) -> PathBuf {
        self.root.join("daemon.toml")
    }

    /// One `<name>.toml` per agent spec.
    pub fn agents_dir(&self) -> PathBuf {
        self.root.join("agents")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// Runtime state the daemon keeps between starts.
    pub fn state_dir(&self) -> PathBuf {
        self.root.join("state")
    }

    /// Holds the single-instance lock and the daemon pid.
    pub fn lock_file(&self) -> PathBuf {
        self.root.join("daemon.lock")
    }
}

fn default_root() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        if let Some(x) = std::env::var_os("XDG_CONFIG_HOME").filter(|x| !x.is_empty()) {
            return Some(PathBuf::from(x).join("cortadis"));
        }
        dirs::home_dir().map(|h| h.join(".config").join("cortadis"))
    }
    #[cfg(not(unix))]
    {
        dirs::config_dir().map(|c| c.join("cortadis"))
    }
}

#[cfg(unix)]
fn default_socket(root: &Path) -> PathBuf {
    root.join("daemon.sock")
}

#[cfg(not(unix))]
fn default_socket(_root: &Path) -> PathBuf {
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
    PathBuf::from(format!(r"\\.\pipe\cortadis-daemon-{user}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout() {
        let p = Paths::at("/tmp/c");
        assert_eq!(p.config_file(), PathBuf::from("/tmp/c/daemon.toml"));
        assert_eq!(p.agents_dir(), PathBuf::from("/tmp/c/agents"));
        #[cfg(unix)]
        assert_eq!(p.socket, PathBuf::from("/tmp/c/daemon.sock"));
    }
}
