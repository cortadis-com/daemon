//! Where the daemon and the CLI keep their files, sockets and keychain names.
//!
//! Everything the daemon stores lives in one folder: `$CORTADIS_HOME`, else
//! `$XDG_CONFIG_HOME/<dir>`, else `~/.config/<dir>` on Unix and the
//! platform config dir on Windows. `$CORTADIS_SOCKET` overrides the socket.
//! `<dir>` is `cortadis`, or `cortadis-dev` in a `dev` build ([`FLAVOR`]), so
//! the two builds never share a socket, state, logs or worktrees.
//!
//! The CLI sign-in lives in a separate folder (`CORTADIS_CONFIG_DIR`, else
//! the OS config dir / `dev.<dir>`), because the CLI runs without a daemon.
//!
//! Setting precedence, first match wins: CLI flag, env var, `daemon.toml`,
//! agent spec, default. [`pick`] is the one place that applies it.
//!
//! Agentfiles (#47) are reserved at `agents/<name>/Agentfile`. Specs stay
//! `agents/<name>.toml` so existing installs need no move.

use std::path::{Path, PathBuf};

#[cfg(feature = "dev")]
pub use crate::flavor::DEVELOPMENT;
pub use crate::flavor::{FLAVOR, Flavor, PRODUCTION};

/// First match wins: CLI flag, env var, `daemon.toml`, agent spec, default.
pub fn pick<T>(flag: Option<T>, env: Option<T>, toml: Option<T>, spec: Option<T>, default: T) -> T {
    flag.or(env).or(toml).or(spec).unwrap_or(default)
}

/// Non-empty environment variable.
pub fn env_os(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

/// Non-empty environment variable as UTF-8.
pub fn env_str(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

pub const ENV_HOME: &str = "CORTADIS_HOME";
pub const ENV_SOCKET: &str = "CORTADIS_SOCKET";
pub const ENV_DAEMON_SOCKET: &str = "CORTADIS_DAEMON_SOCKET";
pub const ENV_CONFIG_DIR: &str = "CORTADIS_CONFIG_DIR";
pub const ENV_LOG: &str = "CORTADIS_LOG";
pub const ENV_KEYCHAIN: &str = "CORTADIS_KEYCHAIN";
pub const ENV_LINK: &str = "CORTADIS_LINK";

/// OS keychain service for this flavor.
pub const fn keychain_service() -> &'static str {
    FLAVOR.keychain_service
}

/// Harness sign-in token.
pub fn keychain_harness(harness: &str) -> String {
    format!("harness/{harness}")
}

/// Machine transcript data key.
pub const KEYCHAIN_TRANSCRIPT: &str = "transcripts/key";

/// Cortadis agent token. `host` is the API host, `agent_id` the server id.
pub fn keychain_agent_token(host: &str, agent_id: &str) -> String {
    format!("agent-token:{host}:{agent_id}")
}

/// User home folder.
pub fn home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

/// CLI folder name under the OS config dir: `dev.cortadis` / `dev.cortadis-dev`.
pub fn cli_dir_name() -> String {
    format!("dev.{}", FLAVOR.dir_name)
}

/// CLI files: `CORTADIS_CONFIG_DIR`, else the OS config dir / [`cli_dir_name`].
pub fn cli_config_dir() -> Option<PathBuf> {
    if let Some(dir) = env_os(ENV_CONFIG_DIR) {
        return Some(PathBuf::from(dir));
    }
    dirs::config_dir().map(|d| d.join(cli_dir_name()))
}

/// `https://api.example.com` -> `api.example.com`; a port stays, as `host_8443`.
pub fn server_key(api_url: &str) -> String {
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

/// Credentials for `api`. Local APIs keep `credentials.toml`; others
/// `servers/<host>.toml`.
pub fn credentials_file(dir: &Path, api_url: &str, local: bool) -> PathBuf {
    if local {
        dir.join("credentials.toml")
    } else {
        dir.join("servers")
            .join(format!("{}.toml", server_key(api_url)))
    }
}

pub fn cli_locks_dir(cli_dir: &Path) -> PathBuf {
    cli_dir.join("locks")
}

pub fn cli_mcp_config(cli_dir: &Path, handle: &str) -> PathBuf {
    cli_dir.join("mcp").join(format!(
        "{}.json",
        handle.trim_start_matches('@').replace('/', "-")
    ))
}

pub fn cli_claude_settings(cli_dir: &Path, handle: &str) -> PathBuf {
    cli_dir.join("claude").join(format!(
        "{}.settings.json",
        handle.trim_start_matches('@').replace('/', "-")
    ))
}

pub fn cli_claude_sessions(cli_dir: &Path) -> PathBuf {
    cli_dir.join("claude").join("sessions")
}

/// Shared skills copy used by `cortadis setup --link`. Unchanged across
/// flavors so an existing `--link` install keeps working.
pub fn shared_skills_dir(home: &Path) -> PathBuf {
    home.join(".cortadis").join("skills")
}

/// launchd LaunchAgent plist.
pub fn launchd_plist(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents")
        .join(format!("{}.plist", FLAVOR.launchd_label))
}

/// systemd user unit.
pub fn systemd_unit_file(home: &Path, xdg_config_home: Option<&Path>) -> PathBuf {
    xdg_config_home
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join(".config"))
        .join("systemd/user")
        .join(FLAVOR.systemd_unit)
}

/// Names wiped from the daemon folder. Only these, so a `CORTADIS_HOME`
/// pointing at a shared folder loses nothing else.
pub const DATA_ENTRIES: &[&str] = &[
    "agents",
    "logs",
    "state",
    "transcripts",
    "worktrees",
    "gitguard",
    "vm",
    "mcp",
    "daemon.toml",
    "service.xml",
    "daemon.lock",
    "daemon.sock",
    "daemon.sock.lock",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    pub root: PathBuf,
    /// Unix socket path, or the named pipe name on Windows.
    pub socket: PathBuf,
}

impl Paths {
    /// Resolve from the environment.
    pub fn from_env() -> Option<Self> {
        let root = match env_os(ENV_HOME) {
            Some(p) => PathBuf::from(p),
            None => default_root()?,
        };
        let mut paths = Self::at(root);
        if let Some(s) = env_os(ENV_SOCKET) {
            paths.socket = PathBuf::from(s);
        }
        Some(paths)
    }

    /// CLI: `--daemon-socket` / `CORTADIS_DAEMON_SOCKET`, then the daemon's
    /// own rules. A `CORTADIS_SOCKET` value that looks like a URL is ignored
    /// (the CLI uses that name for the WebSocket URL).
    pub fn from_cli(socket_flag: Option<&Path>) -> Option<Self> {
        let root = match env_os(ENV_HOME) {
            Some(p) => PathBuf::from(p),
            None => default_root()?,
        };
        let mut paths = Self::at(root);
        let flag = socket_flag.map(Path::to_path_buf);
        let env = env_os(ENV_DAEMON_SOCKET).map(PathBuf::from).or_else(|| {
            env_os(ENV_SOCKET)
                .filter(|s| !s.to_string_lossy().contains("://"))
                .map(PathBuf::from)
        });
        paths.socket = pick(flag, env, None, None, paths.socket);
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

    /// Agent spec: `agents/<name>.toml`.
    pub fn agent_spec(&self, name: &str) -> PathBuf {
        self.agents_dir().join(format!("{name}.toml"))
    }

    /// Per-agent folder reserved for Agentfiles: `agents/<name>/`.
    pub fn agent_dir(&self, name: &str) -> PathBuf {
        self.agents_dir().join(name)
    }

    /// Reserved Agentfile path. Not read yet.
    pub fn agentfile(&self, name: &str) -> PathBuf {
        self.agent_dir(name).join("Agentfile")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    pub fn daemon_log(&self) -> PathBuf {
        self.logs_dir().join("daemon.log")
    }

    pub fn service_log(&self) -> PathBuf {
        self.logs_dir().join("service.log")
    }

    /// Old plaintext session logs, migrated on start.
    pub fn legacy_agent_logs_dir(&self) -> PathBuf {
        self.logs_dir().join("agents")
    }

    /// Session transcripts, one folder per agent (encrypted at rest).
    pub fn transcripts_dir(&self) -> PathBuf {
        self.root.join("transcripts")
    }

    pub fn transcript_agent_dir(&self, agent: &str) -> PathBuf {
        self.transcripts_dir().join(agent)
    }

    /// Runtime state the daemon keeps between starts.
    pub fn state_dir(&self) -> PathBuf {
        self.root.join("state")
    }

    pub fn agents_state(&self) -> PathBuf {
        self.state_dir().join("agents.json")
    }

    /// Link delivery and last-seen room seqs. No secrets.
    pub fn link_state(&self) -> PathBuf {
        self.state_dir().join("link.json")
    }

    /// Holds the single-instance lock and the daemon pid (`<socket>.lock`).
    pub fn lock_file(&self) -> PathBuf {
        let mut s = self.socket.as_os_str().to_owned();
        s.push(".lock");
        PathBuf::from(s)
    }

    pub fn worktrees_dir(&self) -> PathBuf {
        self.root.join("worktrees")
    }

    pub fn worktree(&self, name: &str) -> PathBuf {
        self.worktrees_dir().join(name)
    }

    pub fn gitguard_dir(&self) -> PathBuf {
        self.root.join("gitguard")
    }

    pub fn gitguard_record(&self, agent: &str) -> PathBuf {
        self.gitguard_dir().join(agent)
    }

    pub fn gitguard_hooks(&self, agent: &str) -> PathBuf {
        self.gitguard_dir().join(format!("{agent}.d"))
    }

    pub fn mcp_dir(&self) -> PathBuf {
        self.root.join("mcp")
    }

    pub fn mcp_agent_dir(&self, agent: &str) -> PathBuf {
        self.mcp_dir().join(agent)
    }

    pub fn mcp_session_dir(&self, agent: &str, session: u64) -> PathBuf {
        self.mcp_agent_dir(agent).join(session.to_string())
    }

    pub fn vm_dir(&self) -> PathBuf {
        self.root.join("vm")
    }

    pub fn vm_image_dir(&self) -> PathBuf {
        self.vm_dir().join("image")
    }

    pub fn vm_state_dir(&self, container: &str) -> PathBuf {
        self.vm_dir().join(container)
    }

    /// Windows service definition, unused on Unix.
    pub fn service_xml(&self) -> PathBuf {
        self.root.join("service.xml")
    }

    /// Login service file for this machine.
    pub fn service_unit_path(
        &self,
        home: &Path,
        xdg_config_home: Option<&Path>,
        manager: crate::service::ServiceManager,
    ) -> PathBuf {
        match manager {
            crate::service::ServiceManager::Launchd => launchd_plist(home),
            crate::service::ServiceManager::Systemd => systemd_unit_file(home, xdg_config_home),
            crate::service::ServiceManager::Windows => self.service_xml(),
        }
    }
}

/// One-time, idempotent layout migrations. Copies first; the old path is
/// removed only after the copy exists. User data is never deleted without
/// a copy.
pub fn migrate(paths: &Paths) -> Result<(), String> {
    migrate_legacy_lock(paths)?;
    migrate_legacy_specs(paths)?;
    Ok(())
}

/// An earlier helper named the lock `daemon.lock`. The live lock is
/// `<socket>.lock`. Copy a leftover onto the live name when that is missing.
fn migrate_legacy_lock(paths: &Paths) -> Result<(), String> {
    let old = paths.root.join("daemon.lock");
    let new = paths.lock_file();
    if old == new {
        return Ok(());
    }
    copy_then_remove(&old, &new)
}

/// Specs written as `agents/<name>/spec.toml` (the reserved agent folder)
/// are copied to `agents/<name>.toml` when the live spec is missing.
fn migrate_legacy_specs(paths: &Paths) -> Result<(), String> {
    let dir = paths.agents_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Ok(());
    };
    for ent in rd.flatten() {
        let path = ent.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let old = path.join("spec.toml");
        if !old.is_file() {
            continue;
        }
        copy_then_remove(&old, &paths.agent_spec(name))?;
    }
    Ok(())
}

fn copy_then_remove(old: &Path, new: &Path) -> Result<(), String> {
    if !old.exists() {
        return Ok(());
    }
    if new.exists() {
        return Ok(());
    }
    if let Some(dir) = new.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::copy(old, new).map_err(|e| format!("{}: {e}", old.display()))?;
    if new.exists() {
        std::fs::remove_file(old).map_err(|e| format!("{}: {e}", old.display()))?;
    }
    Ok(())
}

fn default_root() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        if let Some(x) = env_os("XDG_CONFIG_HOME") {
            return Some(PathBuf::from(x).join(FLAVOR.dir_name));
        }
        home_dir().map(|h| h.join(".config").join(FLAVOR.dir_name))
    }
    #[cfg(not(unix))]
    {
        dirs::config_dir().map(|c| c.join(FLAVOR.dir_name))
    }
}

#[cfg(unix)]
fn default_socket(root: &Path) -> PathBuf {
    root.join("daemon.sock")
}

#[cfg(not(unix))]
fn default_socket(_root: &Path) -> PathBuf {
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
    PathBuf::from(format!(r"\\.\pipe\{}-{user}", FLAVOR.pipe_prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cdt-paths-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn layout() {
        let p = Paths::at("/tmp/c");
        assert_eq!(p.config_file(), PathBuf::from("/tmp/c/daemon.toml"));
        assert_eq!(p.agents_dir(), PathBuf::from("/tmp/c/agents"));
        assert_eq!(p.agent_spec("rev"), PathBuf::from("/tmp/c/agents/rev.toml"));
        assert_eq!(
            p.agentfile("rev"),
            PathBuf::from("/tmp/c/agents/rev/Agentfile")
        );
        assert_eq!(p.worktree("rev"), PathBuf::from("/tmp/c/worktrees/rev"));
        assert_eq!(
            p.gitguard_record("rev"),
            PathBuf::from("/tmp/c/gitguard/rev")
        );
        assert_eq!(p.link_state(), PathBuf::from("/tmp/c/state/link.json"));
        assert_eq!(p.daemon_log(), PathBuf::from("/tmp/c/logs/daemon.log"));
        #[cfg(unix)]
        {
            assert_eq!(p.socket, PathBuf::from("/tmp/c/daemon.sock"));
            assert_eq!(p.lock_file(), PathBuf::from("/tmp/c/daemon.sock.lock"));
        }
    }

    /// The default folder is per flavor: `~/.config/cortadis` or
    /// `~/.config/cortadis-dev`.
    #[cfg(unix)]
    #[test]
    fn default_folder_per_flavor() {
        let root = default_root().unwrap();
        let want = if cfg!(feature = "dev") {
            "cortadis-dev"
        } else {
            "cortadis"
        };
        assert_eq!(root.file_name().unwrap(), want);
        assert_eq!(FLAVOR.dir_name, want);
        assert_eq!(cli_dir_name(), format!("dev.{want}"));
    }

    #[test]
    fn pick_order() {
        assert_eq!(pick(Some(1), Some(2), Some(3), Some(4), 5), 1);
        assert_eq!(pick(None, Some(2), Some(3), Some(4), 5), 2);
        assert_eq!(pick(None, None, Some(3), Some(4), 5), 3);
        assert_eq!(pick(None, None, None, Some(4), 5), 4);
        assert_eq!(pick(None, None, None, None, 5), 5);
    }

    #[test]
    fn keychain_names() {
        assert_eq!(keychain_harness("codex"), "harness/codex");
        assert_eq!(KEYCHAIN_TRANSCRIPT, "transcripts/key");
        assert_eq!(
            keychain_agent_token("api.example.com", "ag_1"),
            "agent-token:api.example.com:ag_1"
        );
        assert_eq!(keychain_service(), FLAVOR.keychain_service);
    }

    #[test]
    fn migrate_copies_then_removes_and_is_idempotent() {
        let root = scratch("mig");
        let p = Paths::at(&root);
        std::fs::create_dir_all(p.agents_dir()).unwrap();
        std::fs::write(root.join("daemon.lock"), b"12").unwrap();
        let folder = p.agent_dir("rev");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("spec.toml"), b"name = \"rev\"\n").unwrap();

        migrate(&p).unwrap();
        assert!(p.lock_file().exists());
        assert!(!root.join("daemon.lock").exists());
        assert_eq!(
            std::fs::read_to_string(p.agent_spec("rev")).unwrap(),
            "name = \"rev\"\n"
        );
        assert!(!folder.join("spec.toml").exists());
        assert!(folder.exists(), "agent folder kept for Agentfile");

        migrate(&p).unwrap();
        assert!(p.lock_file().exists());
        assert!(p.agent_spec("rev").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn migrate_does_not_overwrite_live_files() {
        let root = scratch("keep");
        let p = Paths::at(&root);
        std::fs::create_dir_all(p.agents_dir()).unwrap();
        std::fs::write(p.lock_file(), b"live").unwrap();
        std::fs::write(root.join("daemon.lock"), b"old").unwrap();
        std::fs::write(p.agent_spec("rev"), b"live-spec").unwrap();
        let folder = p.agent_dir("rev");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("spec.toml"), b"old-spec").unwrap();

        migrate(&p).unwrap();
        assert_eq!(std::fs::read(p.lock_file()).unwrap(), b"live");
        assert_eq!(std::fs::read(p.agent_spec("rev")).unwrap(), b"live-spec");
        assert!(root.join("daemon.lock").exists());
        assert!(folder.join("spec.toml").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn service_paths() {
        let home = Path::new("/Users/me");
        let plist = launchd_plist(home);
        assert!(plist.ends_with(format!("{}.plist", FLAVOR.launchd_label)));
        let unit = systemd_unit_file(home, None);
        assert!(unit.ends_with(FLAVOR.systemd_unit));
        let xdg = systemd_unit_file(home, Some(Path::new("/xdg")));
        assert!(xdg.starts_with("/xdg/systemd/user"));
    }
}
