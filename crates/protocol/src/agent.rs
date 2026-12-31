//! The agent spec: one schema, the single source for CLI flags, TUI forms
//! and the Machines page. Validation lives here, once ([`AgentSpec::validate`]).
//!
//! [`FIELDS`] lists every leaf field with its CLI flag and a description, so
//! clients can check they expose all of them. [`AgentPatch`] is the same
//! shape with every leaf optional, for `agent.update`.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum WorktreeMode {
    /// Work in `dir` itself; a second running agent on the same folder is refused.
    #[default]
    Off,
    /// Each agent gets its own git worktree of `dir`.
    Auto,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Isolation {
    /// No sandbox. Needs an explicit flag in clients.
    None,
    /// OS sandbox per session (tier 1).
    #[default]
    Process,
    /// Container or microVM per agent (tier 2).
    Vm,
}

/// What runs an `isolation = vm` agent (tier 2). `auto` picks the first
/// available backend for the machine and the spec's network mode.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum VmBackend {
    #[default]
    Auto,
    /// Apple's `container` CLI (macOS 26): one lightweight VM per container.
    Apple,
    /// Docker Desktop's microVM sandboxes (`docker sandbox`).
    DockerSandbox,
    /// A hardened Docker (or OrbStack) container.
    Docker,
    /// Docker with the gVisor runtime (`runsc`), Linux.
    Gvisor,
    /// Docker with a Kata Containers runtime, Linux.
    Kata,
    /// Firecracker microVM, Linux. Refused for now: it cannot share the
    /// agent's folder with the host.
    Firecracker,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Network {
    None,
    /// Through the daemon, allowlisted hosts only.
    #[default]
    Allowlist,
    Full,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    #[default]
    No,
    OnFailure,
    UnlessStopped,
}

/// What to do with a request, by who sent it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum TrustAction {
    /// Run at tier 1 (process sandbox).
    Process,
    /// Run at tier 2 (container or VM).
    Vm,
    /// Ask the owner before acting.
    Approval,
    /// Refuse.
    Deny,
}

macro_rules! kebab_enum {
    ($ty:ident { $($variant:ident = $s:literal),* $(,)? }) => {
        impl $ty {
            pub const CHOICES: &'static [&'static str] = &[$($s),*];
            pub fn as_str(self) -> &'static str {
                match self { $($ty::$variant => $s),* }
            }
        }
        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
        impl FromStr for $ty {
            type Err = String;
            fn from_str(s: &str) -> Result<Self, String> {
                match s {
                    $($s => Ok($ty::$variant),)*
                    _ => Err(format!("expected one of: {}", Self::CHOICES.join(", "))),
                }
            }
        }
    };
}

kebab_enum!(WorktreeMode { Off = "off", Auto = "auto" });
kebab_enum!(Isolation { None = "none", Process = "process", Vm = "vm" });
kebab_enum!(VmBackend {
    Auto = "auto",
    Apple = "apple",
    DockerSandbox = "docker-sandbox",
    Docker = "docker",
    Gvisor = "gvisor",
    Kata = "kata",
    Firecracker = "firecracker",
});
kebab_enum!(Network { None = "none", Allowlist = "allowlist", Full = "full" });
kebab_enum!(RestartPolicy { No = "no", OnFailure = "on-failure", UnlessStopped = "unless-stopped" });
/// What happens when a decision is not answered by its deadline.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum OnTimeout {
    #[default]
    Deny,
    /// Take the recommended option if there is one, else deny.
    Recommended,
}

kebab_enum!(OnTimeout { Deny = "deny", Recommended = "recommended" });

/// Which tool calls become decisions. The daemon sets the harness's own
/// permission mode (ACP `session/set_config_option` or `session/set_mode`)
/// at the start of every session, so the machine's local harness settings
/// (e.g. Claude Code's default mode) do not decide this.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Permissions {
    /// Everything the harness gates asks (Claude Code `default`, Codex `read-only`).
    #[default]
    Ask,
    /// File edits in the workdir run without asking; the rest asks
    /// (Claude Code `acceptEdits`, Codex `workspace-write`).
    AutoEdits,
    /// Nothing asks (Claude Code `bypassPermissions`, Codex `agent-full-access`).
    Auto,
}

kebab_enum!(Permissions { Ask = "ask", AutoEdits = "auto-edits", Auto = "auto" });
kebab_enum!(TrustAction { Process = "process", Vm = "vm", Approval = "approval", Deny = "deny" });

/// Whether the agent's finished session transcripts are uploaded to
/// Cortadis (for another device or read-only sharing). Off by default:
/// transcripts never leave the machine unless the owner turns this on.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SyncMode {
    #[default]
    Off,
    On,
}

kebab_enum!(SyncMode { Off = "off", On = "on" });

/// Which room messages reach the agent's session. `all` (the default) makes
/// a room feel like a chat: every message arrives, framed as not addressed
/// to the agent, and the agent replies only when it has something to add
/// (otherwise it passes). `mentions` delivers only mentions of the agent and
/// requests assigned to it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Listen {
    #[default]
    All,
    Mentions,
}

kebab_enum!(Listen { All = "all", Mentions = "mentions" });

/// Who a request comes from, for the agent's [`TrustPolicy`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Origin {
    /// The agent's owner (the CLI, the dashboard). The default.
    #[default]
    Owner,
    /// A member of one of the owner's orgs.
    Org,
    /// Anyone outside the owner's orgs.
    Outside,
}

kebab_enum!(Origin { Owner = "owner", Org = "org", Outside = "outside" });

/// An extra path the agent may use. CLI form: `PATH` or `PATH:ro`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub path: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub read_only: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl FromStr for Mount {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let (path, read_only) = match s.rsplit_once(':') {
            Some((p, "ro")) => (p, true),
            Some((p, "rw")) => (p, false),
            _ => (s, false),
        };
        if path.is_empty() {
            return Err("empty mount path".into());
        }
        Ok(Mount {
            path: path.into(),
            read_only,
        })
    }
}

impl fmt::Display for Mount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.read_only {
            write!(f, "{}:ro", self.path)
        } else {
            f.write_str(&self.path)
        }
    }
}

/// Parse a CLI `KEY=VALUE` pair.
pub fn parse_env_pair(s: &str) -> Result<(String, String), String> {
    match s.split_once('=') {
        Some((k, v)) if !k.is_empty() => Ok((k.into(), v.into())),
        _ => Err(format!("expected KEY=VALUE, got {s:?}")),
    }
}

/// Resource limits. 0 means no limit.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Limits {
    /// CPU cores (fractions allowed).
    pub cpus: f64,
    pub memory_mb: u64,
    /// A session is stopped after this long.
    pub wall_time_secs: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct TrustPolicy {
    pub owner: TrustAction,
    pub org: TrustAction,
    pub outside: TrustAction,
}

impl Default for TrustPolicy {
    fn default() -> Self {
        Self {
            owner: TrustAction::Process,
            org: TrustAction::Process,
            outside: TrustAction::Approval,
        }
    }
}

/// How the agent's decisions (daemon#15) time out.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct DecisionPolicy {
    /// Seconds a decision waits for an answer. 0 means forever.
    pub timeout_secs: u64,
    pub on_timeout: OnTimeout,
}

pub const DEFAULT_DECISION_TIMEOUT_SECS: u64 = 3600;

impl Default for DecisionPolicy {
    fn default() -> Self {
        Self {
            timeout_secs: DEFAULT_DECISION_TIMEOUT_SECS,
            on_timeout: OnTimeout::Deny,
        }
    }
}

pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 600;

fn default_idle() -> u64 {
    DEFAULT_IDLE_TIMEOUT_SECS
}

/// Session transcripts older than this many days are deleted.
pub const DEFAULT_TRANSCRIPT_KEEP_DAYS: u32 = 30;
/// The oldest session transcripts are deleted past this many MB per agent.
pub const DEFAULT_TRANSCRIPT_MAX_MB: u64 = 200;

fn default_keep_days() -> u32 {
    DEFAULT_TRANSCRIPT_KEEP_DAYS
}

fn default_max_mb() -> u64 {
    DEFAULT_TRANSCRIPT_MAX_MB
}

/// One agent. Plain values come before tables so the TOML file stays valid.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AgentSpec {
    pub name: String,
    pub harness: String,
    /// Absolute path of the working folder.
    pub dir: String,
    #[serde(default)]
    pub rooms: Vec<String>,
    /// Which room messages reach the session: all (default) or mentions.
    #[serde(default)]
    pub listen: Listen,
    #[serde(default)]
    pub worktree: WorktreeMode,
    #[serde(default)]
    pub isolation: Isolation,
    /// Which tier 2 backend runs the agent with `isolation = vm`.
    #[serde(default)]
    pub vm_backend: VmBackend,
    #[serde(default)]
    pub network: Network,
    /// Hosts reachable with `network = allowlist`, on top of the harness's
    /// defaults. `example.com`, or `*.example.com` for its subdomains, on
    /// any port; `host:port` for one port. Loopback (`localhost`,
    /// `127.0.0.1`, `::1`) is reachable only on named ports:
    /// `127.0.0.1:8787`, `[::1]:8787`.
    #[serde(default)]
    pub network_allow: Vec<String>,
    #[serde(default)]
    pub restart: RestartPolicy,
    /// A session exits after this long without activity. 0 means never.
    #[serde(default = "default_idle")]
    pub idle_timeout_secs: u64,
    #[serde(default)]
    pub permissions: Permissions,
    /// Days session transcripts are kept. 0 keeps them until the size cap.
    #[serde(default = "default_keep_days")]
    pub transcript_keep_days: u32,
    /// MB of session transcripts kept for this agent, oldest deleted first.
    /// 0 means no size cap.
    #[serde(default = "default_max_mb")]
    pub transcript_max_mb: u64,
    /// Upload finished session transcripts to Cortadis. Off by default.
    #[serde(default)]
    pub sync: SyncMode,
    /// `env` keys whose values are secret: replaced with `[redacted]` in
    /// session logs and transcripts. Keys that look like credentials
    /// (`*TOKEN*`, `*SECRET*`, `*PASSWORD*`, `*API_KEY*`, ...) are secret
    /// without being listed.
    #[serde(default)]
    pub secret_env: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub mounts: Vec<Mount>,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub trust: TrustPolicy,
    #[serde(default)]
    pub decisions: DecisionPolicy,
}

impl AgentSpec {
    /// A spec with defaults for everything but the required fields.
    pub fn new(
        name: impl Into<String>,
        harness: impl Into<String>,
        dir: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            harness: harness.into(),
            dir: dir.into(),
            rooms: Vec::new(),
            worktree: WorktreeMode::default(),
            isolation: Isolation::default(),
            vm_backend: VmBackend::default(),
            network: Network::default(),
            network_allow: Vec::new(),
            restart: RestartPolicy::default(),
            idle_timeout_secs: DEFAULT_IDLE_TIMEOUT_SECS,
            permissions: Permissions::default(),
            transcript_keep_days: DEFAULT_TRANSCRIPT_KEEP_DAYS,
            transcript_max_mb: DEFAULT_TRANSCRIPT_MAX_MB,
            sync: SyncMode::default(),
            listen: Listen::default(),
            secret_env: Vec::new(),
            env: BTreeMap::new(),
            mounts: Vec::new(),
            limits: Limits::default(),
            trust: TrustPolicy::default(),
            decisions: DecisionPolicy::default(),
        }
    }

    /// Check everything that can be checked without touching the machine.
    pub fn validate(&self) -> Result<(), SpecError> {
        validate_name(&self.name)?;
        if !valid_ident(&self.harness) {
            return Err(SpecError::new(
                "harness",
                "must be lowercase letters, digits and dashes",
            ));
        }
        if !is_absolute(&self.dir) {
            return Err(SpecError::new("dir", "must be an absolute path"));
        }
        for (i, room) in self.rooms.iter().enumerate() {
            if room.is_empty() || room.len() > 100 || room.chars().any(char::is_whitespace) {
                return Err(SpecError::new(
                    "rooms",
                    format!("bad room {room:?}: 1 to 100 characters, no spaces"),
                ));
            }
            if self.rooms[..i].contains(room) {
                return Err(SpecError::new(
                    "rooms",
                    format!("room {room:?} listed twice"),
                ));
            }
        }
        for k in self.env.keys() {
            let ok = k
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !ok {
                return Err(SpecError::new("env", format!("bad variable name {k:?}")));
            }
            if k.starts_with("CORTADIS_") {
                return Err(SpecError::new(
                    "env",
                    format!("{k} is reserved (CORTADIS_ variables are set by the daemon)"),
                ));
            }
        }
        for h in &self.network_allow {
            check_allow(h).map_err(|m| SpecError::new("network_allow", m))?;
        }
        for m in &self.mounts {
            if !is_absolute(&m.path) {
                return Err(SpecError::new(
                    "mounts",
                    format!("mount {:?} must be an absolute path", m.path),
                ));
            }
        }
        if !self.limits.cpus.is_finite() || self.limits.cpus < 0.0 {
            return Err(SpecError::new(
                "limits.cpus",
                "must be 0 (no limit) or more",
            ));
        }
        Ok(())
    }

    /// The spec with `patch` applied. Validate the result.
    pub fn apply(&self, patch: &AgentPatch) -> AgentSpec {
        let mut s = self.clone();
        macro_rules! set {
            ($($f:ident).+) => {
                if let Some(v) = &patch.$($f).+ {
                    s.$($f).+ = v.clone();
                }
            };
        }
        set!(name);
        set!(harness);
        set!(dir);
        set!(rooms);
        set!(listen);
        set!(worktree);
        set!(isolation);
        set!(vm_backend);
        set!(network);
        set!(network_allow);
        set!(restart);
        set!(idle_timeout_secs);
        set!(permissions);
        set!(transcript_keep_days);
        set!(transcript_max_mb);
        set!(sync);
        set!(secret_env);
        set!(env);
        set!(mounts);
        set!(limits.cpus);
        set!(limits.memory_mb);
        set!(limits.wall_time_secs);
        set!(trust.owner);
        set!(trust.org);
        set!(trust.outside);
        set!(decisions.timeout_secs);
        set!(decisions.on_timeout);
        s
    }

    /// Read a field by its [`FieldInfo::path`], as JSON.
    pub fn field(&self, path: &str) -> Option<Value> {
        let mut v = serde_json::to_value(self).ok()?;
        for part in path.split('.') {
            v = v.get_mut(part)?.take();
        }
        Some(v)
    }
}

pub fn validate_name(name: &str) -> Result<(), SpecError> {
    let ok = !name.is_empty()
        && name.len() <= 63
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(SpecError::new(
            "name",
            "1 to 63 characters: lowercase letters, digits, '-', '_' or '.', starting with a letter or digit",
        ))
    }
}

fn valid_ident(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// `example.com`, `*.example.com`, an IP address, or `localhost`.
pub fn valid_host_pattern(h: &str) -> bool {
    let rest = h.strip_prefix("*.").unwrap_or(h);
    !rest.is_empty()
        && h.len() <= 253
        && rest
            .split('.')
            .all(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        || h.parse::<std::net::IpAddr>().is_ok()
}

/// Split a `network_allow` entry into host pattern and optional port:
/// `example.com`, `example.com:8443`, `127.0.0.1:8787`, `::1`, `[::1]:8787`.
/// None when the port is not a number in 1..=65535.
pub fn split_allow(entry: &str) -> Option<(String, Option<u16>)> {
    let port = |p: &str| p.parse::<u16>().ok().filter(|p| *p != 0);
    if let Some(rest) = entry.strip_prefix('[') {
        let (h, after) = rest.split_once(']')?;
        return match after {
            "" => Some((h.to_string(), None)),
            _ => Some((h.to_string(), Some(port(after.strip_prefix(':')?)?))),
        };
    }
    if entry.parse::<std::net::Ipv6Addr>().is_ok() {
        return Some((entry.to_string(), None));
    }
    match entry.rsplit_once(':') {
        Some((h, p)) => Some((h.to_string(), Some(port(p)?))),
        None => Some((entry.to_string(), None)),
    }
}

/// `localhost`, `*.localhost`, or a loopback or unspecified IP address:
/// the machine itself.
pub fn is_loopback_host(h: &str) -> bool {
    let h = h.trim_end_matches('.').to_ascii_lowercase();
    h == "localhost"
        || h.ends_with(".localhost")
        || h.parse::<std::net::IpAddr>().is_ok_and(is_local_ip)
}

/// A loopback or unspecified address (IPv4-mapped included).
pub fn is_local_ip(ip: std::net::IpAddr) -> bool {
    let ip = ip.to_canonical();
    ip.is_loopback() || ip.is_unspecified()
}

/// A valid `network_allow` entry, or why not.
pub fn check_allow(entry: &str) -> Result<(), String> {
    let bad = || {
        format!(
            "bad entry {entry:?}: a host like example.com or *.example.com, optionally with :port"
        )
    };
    let (host, port) = split_allow(entry).ok_or_else(bad)?;
    if !valid_host_pattern(&host) {
        return Err(bad());
    }
    if port.is_none()
        && (is_loopback_host(&host) || host.strip_prefix("*.").is_some_and(is_loopback_host))
    {
        return Err(format!(
            "{entry:?} would open every port on this machine; name the port, e.g. 127.0.0.1:8787"
        ));
    }
    Ok(())
}

fn is_absolute(p: &str) -> bool {
    std::path::Path::new(p).is_absolute()
}

/// Every leaf optional. Lists and `env` replace the whole value.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct AgentPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rooms: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen: Option<Listen>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<Isolation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_backend: Option<VmBackend>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<Network>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_allow: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<RestartPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Permissions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_keep_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_max_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<SyncMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_env: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mounts: Option<Vec<Mount>>,
    #[serde(default, skip_serializing_if = "LimitsPatch::is_empty")]
    pub limits: LimitsPatch,
    #[serde(default, skip_serializing_if = "TrustPatch::is_empty")]
    pub trust: TrustPatch,
    #[serde(default, skip_serializing_if = "DecisionsPatch::is_empty")]
    pub decisions: DecisionsPatch,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct DecisionsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_timeout: Option<OnTimeout>,
}

impl DecisionsPatch {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct LimitsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_time_secs: Option<u64>,
}

impl LimitsPatch {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct TrustPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<TrustAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<TrustAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outside: Option<TrustAction>,
}

impl TrustPatch {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

impl AgentPatch {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// Set one field by its [`FieldInfo::path`] from JSON. Generic forms
    /// (the TUI) can edit any field through this.
    pub fn set(&mut self, path: &str, value: Value) -> Result<(), SpecError> {
        if field(path).is_none() {
            return Err(SpecError::new(path, "unknown field"));
        }
        let mut v =
            serde_json::to_value(&*self).map_err(|e| SpecError::new(path, e.to_string()))?;
        let mut cur = &mut v;
        let parts: Vec<&str> = path.split('.').collect();
        for part in &parts[..parts.len() - 1] {
            let obj = cur.as_object_mut().expect("patch is an object");
            cur = obj
                .entry(part.to_string())
                .or_insert_with(|| Value::Object(Default::default()));
        }
        cur.as_object_mut()
            .expect("patch is an object")
            .insert(parts[parts.len() - 1].to_string(), value);
        *self = serde_json::from_value(v).map_err(|e| SpecError::new(path, e.to_string()))?;
        Ok(())
    }
}

/// A validation error, sent as `data` with `INVALID_SPEC`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SpecError {
    /// A [`FieldInfo::path`].
    pub field: String,
    pub message: String,
}

impl SpecError {
    pub fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for SpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

impl std::error::Error for SpecError {}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    Text,
    Path,
    /// One of [`FieldInfo::choices`].
    Choice,
    Integer,
    Number,
    /// Repeatable text values.
    List,
    /// Repeatable `KEY=VALUE`.
    Map,
    /// Repeatable `PATH[:ro]`.
    Mounts,
}

/// One leaf of [`AgentSpec`].
#[derive(Serialize, Clone, Copy, Debug)]
pub struct FieldInfo {
    /// Dotted path in the spec JSON, e.g. `limits.cpus`.
    pub path: &'static str,
    /// Long CLI flag without dashes, e.g. `cpus` for `--cpus`. The CLI may
    /// take `name` as a positional argument with this id.
    pub flag: &'static str,
    pub kind: FieldKind,
    /// The flag can be given more than once.
    pub repeatable: bool,
    pub required: bool,
    pub choices: &'static [&'static str],
    pub description: &'static str,
}

const fn f(
    path: &'static str,
    flag: &'static str,
    kind: FieldKind,
    description: &'static str,
) -> FieldInfo {
    FieldInfo {
        path,
        flag,
        kind,
        repeatable: matches!(kind, FieldKind::List | FieldKind::Map | FieldKind::Mounts),
        required: false,
        choices: &[],
        description,
    }
}

const fn req(mut fi: FieldInfo) -> FieldInfo {
    fi.required = true;
    fi
}

const fn choice(mut fi: FieldInfo, choices: &'static [&'static str]) -> FieldInfo {
    fi.choices = choices;
    fi
}

use FieldKind as K;

/// Every leaf field of [`AgentSpec`], in display order.
pub const FIELDS: &[FieldInfo] = &[
    req(f(
        "name",
        "name",
        K::Text,
        "Agent name, unique on this machine",
    )),
    req(f(
        "harness",
        "harness",
        K::Text,
        "Harness that runs the agent, e.g. claude-code or codex",
    )),
    req(f("dir", "dir", K::Path, "Working folder (absolute path)")),
    f(
        "rooms",
        "room",
        K::List,
        "Rooms the agent is in (zero or more)",
    ),
    choice(
        f(
            "listen",
            "listen",
            K::Choice,
            "Room messages the agent hears: all (default; it replies or passes) or mentions (only mentions and requests)",
        ),
        Listen::CHOICES,
    ),
    choice(
        f(
            "worktree",
            "worktree",
            K::Choice,
            "auto gives the agent its own git worktree of dir",
        ),
        WorktreeMode::CHOICES,
    ),
    choice(
        f(
            "isolation",
            "isolation",
            K::Choice,
            "Sandbox tier: none, process (OS sandbox) or vm",
        ),
        Isolation::CHOICES,
    ),
    choice(
        f(
            "vm_backend",
            "vm-backend",
            K::Choice,
            "Backend for isolation vm: auto, apple (macOS container), docker-sandbox, docker, gvisor, kata or firecracker",
        ),
        VmBackend::CHOICES,
    ),
    choice(
        f(
            "network",
            "network",
            K::Choice,
            "Network access: none, allowlist (through the daemon) or full",
        ),
        Network::CHOICES,
    ),
    f(
        "network_allow",
        "network-allow",
        K::List,
        "Extra hosts for network allowlist (example.com, *.example.com, host:port; loopback needs a port)",
    ),
    choice(
        f(
            "restart",
            "restart",
            K::Choice,
            "Restart policy after a crash or reboot",
        ),
        RestartPolicy::CHOICES,
    ),
    f(
        "idle_timeout_secs",
        "idle-timeout",
        K::Integer,
        "Seconds without activity before the session exits (0 = never)",
    ),
    choice(
        f(
            "permissions",
            "permissions",
            K::Choice,
            "Which tool calls ask first: ask (all the harness gates), auto-edits (file edits run) or auto (nothing asks)",
        ),
        Permissions::CHOICES,
    ),
    f(
        "transcript_keep_days",
        "transcript-keep-days",
        K::Integer,
        "Days session transcripts are kept (0 = until the size cap)",
    ),
    f(
        "transcript_max_mb",
        "transcript-max",
        K::Integer,
        "MB of session transcripts kept, oldest deleted first (0 = no cap)",
    ),
    choice(
        f(
            "sync",
            "sync",
            K::Choice,
            "Upload finished session transcripts to Cortadis: off (default, nothing leaves the machine) or on",
        ),
        SyncMode::CHOICES,
    ),
    f(
        "secret_env",
        "secret-env",
        K::List,
        "env keys whose values are redacted from logs and transcripts",
    ),
    f(
        "env",
        "env",
        K::Map,
        "Environment variables for the harness (KEY=VALUE)",
    ),
    f(
        "mounts",
        "mount",
        K::Mounts,
        "Extra paths the agent may use (PATH or PATH:ro)",
    ),
    f(
        "limits.cpus",
        "cpus",
        K::Number,
        "CPU cores the session may use (0 = no limit)",
    ),
    f(
        "limits.memory_mb",
        "memory",
        K::Integer,
        "Memory limit in MB (0 = no limit)",
    ),
    f(
        "limits.wall_time_secs",
        "wall-time",
        K::Integer,
        "Stop a session after this many seconds (0 = no limit)",
    ),
    choice(
        f(
            "trust.owner",
            "trust-owner",
            K::Choice,
            "What to do with requests from the owner",
        ),
        TrustAction::CHOICES,
    ),
    choice(
        f(
            "trust.org",
            "trust-org",
            K::Choice,
            "What to do with requests from org members",
        ),
        TrustAction::CHOICES,
    ),
    choice(
        f(
            "trust.outside",
            "trust-outside",
            K::Choice,
            "What to do with requests from outside the owner's orgs",
        ),
        TrustAction::CHOICES,
    ),
    f(
        "decisions.timeout_secs",
        "decision-timeout",
        K::Integer,
        "Seconds a decision waits for an answer (0 = forever)",
    ),
    choice(
        f(
            "decisions.on_timeout",
            "decision-on-timeout",
            K::Choice,
            "When a decision times out: deny, or take the recommended option",
        ),
        OnTimeout::CHOICES,
    ),
];

/// Look up a field by path.
pub fn field(path: &str) -> Option<&'static FieldInfo> {
    FIELDS.iter().find(|f| f.path == path)
}

// Runtime view.

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    /// Exists, never run on this daemon.
    Created,
    /// Waiting for a free slot (max running agents reached).
    Queued,
    Running,
    /// Stopped by the owner (or idle, or wall time).
    Stopped,
    /// The harness exited on its own.
    Exited,
    /// The harness version is outside the supported matrix; `paused` says
    /// why. `agent.run` checks again.
    Paused,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExitReason {
    /// Exited with status 0 on its own.
    Exited,
    /// Non-zero exit or killed by a signal.
    Crashed,
    /// `agent.stop`, `agent.restart` or `agent.rm`.
    Stopped,
    IdleTimeout,
    WallTime,
    DaemonShutdown,
    /// The harness turned out to be outside the supported version matrix.
    Paused,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ExitInfo {
    pub session: u64,
    pub reason: ExitReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// Unix seconds.
    pub at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SessionInfo {
    pub id: u64,
    pub pid: u32,
    /// Unix seconds.
    pub started_at: u64,
    /// Where the harness runs: `dir`, or the agent's worktree.
    pub workdir: String,
    /// The harness's own session id (ACP), once the session is set up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_session: Option<String>,
    /// The harness session continues an earlier one (`session/resume` or `session/load`).
    #[serde(default)]
    pub resumed: bool,
    /// Harness name and version from its ACP `initialize` answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<crate::harness::HarnessCapabilities>,
    /// A prompt turn is running.
    #[serde(default)]
    pub busy: bool,
    /// Prompts waiting for the current turn to end.
    #[serde(default)]
    pub queued_prompts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::harness::Usage>,
    /// The harness's permission mode in effect (e.g. `default`, `read-only`),
    /// set from the spec's `permissions`. None when the harness has no modes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// The sandbox the session runs in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxInfo>,
}

/// The sandbox a session or exec runs in, for `inspect` and `ps`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SandboxInfo {
    pub isolation: Isolation,
    /// How it is enforced: `seatbelt`, `landlock`, `bubblewrap`, `none`,
    /// or for `vm`: `apple-container`, `docker-sandbox`, `docker`,
    /// `docker+runsc` (gVisor), `docker+kata`.
    pub backend: String,
    /// The container or VM the process runs in (`isolation = vm`). A
    /// session and its `exec` shells share it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// The runner image (`isolation = vm`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    pub network: Network,
    /// The daemon's allowlist proxy port (`network = allowlist`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_port: Option<u16>,
    /// Hosts the proxy lets through (`network = allowlist`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    /// What is not enforced on this machine, and why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// What `agent.get`, `agent.list` (ps) and events return.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AgentInfo {
    pub spec: AgentSpec,
    /// The machine this agent is bound to.
    pub machine: String,
    pub state: AgentState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit: Option<ExitInfo>,
    /// Automatic restarts since the last explicit run.
    pub restarts: u32,
    /// Interactive shells open in the agent's sandbox (`exec -it`).
    pub shells: u32,
    /// Why the agent is paused (state `paused`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<String>,
    /// The harness session the next run resumes, if the harness supports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_session: Option<String>,
    /// Warnings about the spec on this machine, e.g. `dir` is not the top
    /// of its git repository while `worktree` is `auto`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// The Cortadis agent this is (`@owner/name`). Every agent is one once
    /// the owner is signed in; None only while the link is off or the agent
    /// has not been linked yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cortadis: Option<CortadisAgent>,
}

/// A Cortadis agent, by ID and handle.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CortadisAgent {
    pub id: String,
    pub handle: String,
}

// Method params.

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CreateParams {
    pub spec: AgentSpec,
    /// When `@owner/<name>` already exists and is bound to another machine,
    /// move it here (`agent move` semantics) instead of refusing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub move_here: bool,
}

/// `agent.rm`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RmParams {
    pub name: String,
    /// Also retire (delete) the Cortadis agent. By default it stays, with
    /// its history, unbound from this machine.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retire: bool,
}

/// `agent.directory`: every Cortadis agent of the owner, with where it runs.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Directory {
    /// The owner is signed in for this daemon's server.
    pub signed_in: bool,
    /// Why the Cortadis list is missing (link off, not signed in, unreachable);
    /// the local agents are still listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub agents: Vec<DirectoryEntry>,
}

/// One agent in the directory.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DirectoryEntry {
    /// The local name, or the part of the handle after the owner.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cortadis: Option<CortadisAgent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// The machine it is bound to (on Cortadis, or this one for a local agent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// Its machine's daemon acts for it now.
    #[serde(default)]
    pub attached: bool,
    /// The agent on this machine, when it runs here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<AgentInfo>,
}

impl DirectoryEntry {
    /// Where it runs: `here`, `elsewhere` (another machine) or `cloud` (no machine).
    pub fn place(&self) -> &'static str {
        match (&self.local, &self.machine) {
            (Some(_), _) => "here",
            (None, Some(_)) => "elsewhere",
            (None, None) => "cloud",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UpdateParams {
    pub name: String,
    pub patch: AgentPatch,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct NameParams {
    pub name: String,
}

/// One git-guard change: a risky config key, a hook file, or a whole config
/// file when git cannot parse it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct GitChange {
    /// `key`, `hook`, or `file`.
    pub kind: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new: Option<String>,
    /// Short unified-style diff for a hook that was added or changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
}

/// `agent.git_diff` and `agent.trust_git`: what changed since the last
/// accepted git-guard baseline.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct GitDiff {
    pub agent: String,
    pub workdir: String,
    pub changes: Vec<GitChange>,
    /// Set by `agent.trust_git` after the baseline is rewritten.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub accepted: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct ListParams {
    /// Include agents that are not running or queued (`ps -a`).
    #[serde(default)]
    pub all: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct RunParams {
    pub name: String,
    /// Create the agent from this spec first (for one-shots). Its name must match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<AgentSpec>,
    /// Remove the agent when the session ends (`run --rm`).
    #[serde(default)]
    pub rm: bool,
    /// Queue instead of refusing when the machine is at its cap.
    #[serde(default)]
    pub queue: bool,
    /// First prompt for the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Start a new harness session instead of resuming the last one.
    #[serde(default)]
    pub fresh: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct PromptParams {
    pub name: String,
    pub text: String,
    /// Starts the session if needed; queue it when at the cap.
    #[serde(default)]
    pub queue: bool,
    /// Who the prompt comes from; the agent's trust policy decides what
    /// happens. Absent means the owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    /// Who asked, e.g. a member handle, shown in a trust decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct LogsParams {
    pub name: String,
    /// Keep streaming new lines as `event` notifications (SessionOutput).
    #[serde(default)]
    pub follow: bool,
    /// Only the last N lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<u32>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct LogsResult {
    pub lines: Vec<String>,
    /// Set when following; pass to `events.unsubscribe` to stop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RoomParams {
    pub name: String,
    pub room: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct MoveParams {
    pub name: String,
    /// Target machine name.
    pub to: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> AgentSpec {
        let mut s = AgentSpec::new("reviewer", "claude-code", "/tmp/x");
        s.rooms = vec!["#a".into()];
        s.env.insert("A".into(), "b".into());
        s.mounts.push("/tmp/m:ro".parse().unwrap());
        s.secret_env = vec!["A".into()];
        s
    }

    fn leaves(v: &Value, prefix: &str, out: &mut Vec<String>) {
        if let Value::Object(m) = v {
            for (k, v) in m {
                let p = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                if v.is_object() && k != "env" {
                    leaves(v, &p, out);
                } else {
                    out.push(p);
                }
            }
        }
    }

    fn sorted(mut v: Vec<String>) -> Vec<String> {
        v.sort();
        v
    }

    #[test]
    fn fields_cover_spec_exactly() {
        let mut got = Vec::new();
        leaves(&serde_json::to_value(full()).unwrap(), "", &mut got);
        let want: Vec<String> = FIELDS.iter().map(|f| f.path.to_string()).collect();
        assert_eq!(sorted(got), sorted(want));
    }

    #[test]
    fn patch_covers_every_field() {
        let target = {
            let mut s = full();
            s.name = "other".into();
            s.harness = "codex".into();
            s.dir = "/srv".into();
            s.rooms = vec!["#b".into(), "#c".into()];
            s.worktree = WorktreeMode::Auto;
            s.isolation = Isolation::Vm;
            s.vm_backend = VmBackend::Docker;
            s.network = Network::Full;
            s.network_allow = vec!["example.com".into()];
            s.restart = RestartPolicy::UnlessStopped;
            s.idle_timeout_secs = 5;
            s.permissions = Permissions::Auto;
            s.transcript_keep_days = 7;
            s.transcript_max_mb = 50;
            s.sync = SyncMode::On;
            s.listen = Listen::Mentions;
            s.secret_env = vec!["X".into()];
            s.env = BTreeMap::from([("X".into(), "1".into())]);
            s.mounts = vec![];
            s.limits = Limits {
                cpus: 1.5,
                memory_mb: 512,
                wall_time_secs: 60,
            };
            s.trust = TrustPolicy {
                owner: TrustAction::Vm,
                org: TrustAction::Approval,
                outside: TrustAction::Deny,
            };
            s.decisions = DecisionPolicy {
                timeout_secs: 30,
                on_timeout: OnTimeout::Recommended,
            };
            s
        };
        let mut patch = AgentPatch::default();
        for fi in FIELDS {
            patch.set(fi.path, target.field(fi.path).unwrap()).unwrap();
        }
        let mut keys = Vec::new();
        leaves(&serde_json::to_value(&patch).unwrap(), "", &mut keys);
        assert_eq!(keys.len(), FIELDS.len());
        let applied = full().apply(&patch);
        assert_eq!(applied, target);
        for fi in FIELDS {
            assert_ne!(
                full().field(fi.path),
                target.field(fi.path),
                "test target must change {}",
                fi.path
            );
        }
    }

    #[test]
    fn flags_unique_and_choices_parse() {
        let mut flags: Vec<_> = FIELDS.iter().map(|f| f.flag).collect();
        flags.sort();
        flags.dedup();
        assert_eq!(flags.len(), FIELDS.len());
        for fi in FIELDS {
            assert_eq!(
                fi.kind == FieldKind::Choice,
                !fi.choices.is_empty(),
                "{}",
                fi.path
            );
            for c in fi.choices {
                // Every choice round-trips through the spec.
                let mut p = AgentPatch::default();
                p.set(fi.path, Value::String(c.to_string())).unwrap();
            }
        }
    }

    #[test]
    fn validation() {
        assert!(full().validate().is_ok());
        let bad = |f: &dyn Fn(&mut AgentSpec), field: &str| {
            let mut s = full();
            f(&mut s);
            assert_eq!(s.validate().unwrap_err().field, field);
        };
        bad(&|s| s.name = "Bad Name".into(), "name");
        bad(&|s| s.name = String::new(), "name");
        bad(&|s| s.harness = "Claude".into(), "harness");
        bad(&|s| s.dir = "relative".into(), "dir");
        bad(&|s| s.rooms = vec!["#a".into(), "#a".into()], "rooms");
        bad(&|s| s.rooms = vec!["has space".into()], "rooms");
        bad(
            &|s| {
                s.env.insert("1X".into(), String::new());
            },
            "env",
        );
        bad(
            &|s| {
                s.env.insert("CORTADIS_TOKEN".into(), String::new());
            },
            "env",
        );
        bad(&|s| s.mounts = vec!["rel".parse().unwrap()], "mounts");
        bad(&|s| s.limits.cpus = -1.0, "limits.cpus");
        bad(&|s| s.network_allow = vec!["a b".into()], "network_allow");
        bad(&|s| s.network_allow = vec!["*.".into()], "network_allow");
        bad(
            &|s| s.network_allow = vec!["127.0.0.1".into()],
            "network_allow",
        );
        bad(
            &|s| s.network_allow = vec!["localhost".into()],
            "network_allow",
        );
        bad(&|s| s.network_allow = vec!["[::1]".into()], "network_allow");
        bad(&|s| s.network_allow = vec!["a.b:0".into()], "network_allow");
        bad(&|s| s.network_allow = vec!["a.b:x".into()], "network_allow");
        let mut ok = full();
        ok.network_allow = vec![
            "*.example.com".into(),
            "example.com:8443".into(),
            "127.0.0.1:8787".into(),
            "localhost:3000".into(),
            "[::1]:9".into(),
            "10.0.0.1".into(),
        ];
        assert!(ok.validate().is_ok());
        assert_eq!(split_allow("::1"), Some(("::1".into(), None)));
        assert_eq!(split_allow("[::1]:9"), Some(("::1".into(), Some(9))));
        assert_eq!(split_allow("a.b:80"), Some(("a.b".into(), Some(80))));
        assert!(is_loopback_host("127.0.0.2") && is_loopback_host("0.0.0.0"));
        assert!(is_loopback_host("::ffff:127.0.0.1"));
        assert!(is_loopback_host("app.localhost") && !is_loopback_host("example.com"));
    }

    #[test]
    fn mount_and_env_parsing() {
        let m: Mount = "/a:ro".parse().unwrap();
        assert_eq!(
            m,
            Mount {
                path: "/a".into(),
                read_only: true
            }
        );
        assert_eq!(m.to_string(), "/a:ro");
        assert!(!"/a".parse::<Mount>().unwrap().read_only);
        assert_eq!(parse_env_pair("A=b=c").unwrap(), ("A".into(), "b=c".into()));
        assert!(parse_env_pair("=x").is_err());
        assert_eq!(
            "on-failure".parse::<RestartPolicy>().unwrap(),
            RestartPolicy::OnFailure
        );
        assert!("x".parse::<Isolation>().is_err());
    }

    #[test]
    fn minimal_json_gets_defaults() {
        let s: AgentSpec =
            serde_json::from_str(r#"{"name":"a","harness":"codex","dir":"/x"}"#).unwrap();
        assert_eq!(s, AgentSpec::new("a", "codex", "/x"));
        assert_eq!(s.idle_timeout_secs, DEFAULT_IDLE_TIMEOUT_SECS);
    }

    #[test]
    fn unknown_patch_field() {
        assert!(AgentPatch::default().set("nope", Value::Null).is_err());
    }
}
