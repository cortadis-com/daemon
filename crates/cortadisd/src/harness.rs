//! Harnesses: the 20 the daemon knows (cortadis-com/cortadis#346), how each
//! is started over ACP, detection, and the supported-version matrix.
//!
//! Claude Code and Codex run through their ACP shims, maintained under the
//! agentclientprotocol GitHub org (formerly Zed's `claude-code-acp` and
//! `codex-acp`): `@agentclientprotocol/claude-agent-acp` (command
//! `claude-agent-acp`) and `@agentclientprotocol/codex-acp` (command
//! `codex-acp`). Pi runs through a community adapter, `pi-acp` (npm) or
//! `pi-acpinator` (crate), whichever is installed, in that order. The rest
//! get adapters in #12; until then a harness can be
//! run by pointing `[harnesses.<name>] command` in `daemon.toml` at any ACP
//! agent command.

use std::path::{Path, PathBuf};
use std::time::Duration;

use cortadis_daemon_protocol::harness::{
    HarnessCapabilities, HarnessInfo, HarnessProtocol, VersionSupport,
};
use cortadis_daemon_protocol::rpc::{RpcError, codes};

use crate::config::Config;

/// The ACP path for a built-in harness.
pub struct Acp {
    /// The session command (the shim).
    pub command: &'static [&'static str],
    pub install: &'static str,
    pub install_url: &'static str,
    /// The shim versions this daemon is tested with: `>=min, <max`; empty
    /// for none (no version gate).
    pub supported: &'static str,
    /// Other adapter commands, tried in order when `command` is not on PATH.
    pub fallbacks: &'static [&'static str],
}

pub struct Known {
    pub name: &'static str,
    pub display: &'static str,
    /// The harness's own CLI.
    pub cli: &'static str,
    pub install_url: &'static str,
    pub acp: Option<Acp>,
}

const fn h(
    name: &'static str,
    display: &'static str,
    cli: &'static str,
    url: &'static str,
) -> Known {
    Known {
        name,
        display,
        cli,
        install_url: url,
        acp: None,
    }
}

/// The 20 harnesses, in the order of #346. Commands and links for 3 to 20
/// are confirmed per adapter in #12.
pub const KNOWN: &[Known] = &[
    Known {
        name: "claude-code",
        display: "Claude Code",
        cli: "claude",
        install_url: "https://docs.claude.com/en/docs/claude-code/setup",
        acp: Some(Acp {
            command: &["claude-agent-acp"],
            install: "npm install -g @agentclientprotocol/claude-agent-acp",
            install_url: "https://github.com/agentclientprotocol/claude-agent-acp",
            supported: ">=0.100.0, <1.0.0",
            fallbacks: &[],
        }),
    },
    Known {
        name: "codex",
        display: "Codex CLI",
        cli: "codex",
        install_url: "https://github.com/openai/codex",
        acp: Some(Acp {
            command: &["codex-acp"],
            install: "npm install -g @agentclientprotocol/codex-acp",
            install_url: "https://github.com/agentclientprotocol/codex-acp",
            supported: ">=2.0.0, <3.0.0",
            fallbacks: &[],
        }),
    },
    h(
        "copilot",
        "GitHub Copilot CLI",
        "copilot",
        "https://github.com/github/copilot-cli",
    ),
    h(
        "hermes",
        "Hermes Agent",
        "hermes",
        "https://github.com/NousResearch/hermes-agent",
    ),
    h(
        "openclaw",
        "OpenClaw",
        "openclaw",
        "https://github.com/openclaw/openclaw",
    ),
    Known {
        name: "pi",
        display: "pi",
        cli: "pi",
        install_url: "https://github.com/badlogic/pi-mono",
        acp: Some(Acp {
            // Both drive `pi --mode rpc`; two adapters with their own
            // version lines, so no version gate.
            command: &["pi-acp"],
            install: "npm install -g pi-acp (or pi-acpinator)",
            install_url: "https://github.com/svkozak/pi-acp",
            supported: "",
            fallbacks: &["pi-acpinator"],
        }),
    },
    h(
        "opencode",
        "OpenCode",
        "opencode",
        "https://opencode.ai/docs/",
    ),
    h(
        "cursor",
        "Cursor CLI",
        "cursor-agent",
        "https://cursor.com/cli",
    ),
    h(
        "gemini",
        "Gemini CLI",
        "gemini",
        "https://github.com/google-gemini/gemini-cli",
    ),
    h("grok", "Grok Build", "grok", "https://x.ai"),
    h("kilo", "Kilo Code CLI", "kilo", "https://kilo.ai/cli"),
    h(
        "openhands",
        "OpenHands CLI",
        "openhands",
        "https://docs.all-hands.dev",
    ),
    h("cline", "Cline CLI", "cline", "https://cline.bot/cli"),
    h(
        "aider",
        "Aider",
        "aider",
        "https://aider.chat/docs/install.html",
    ),
    h(
        "qwen",
        "Qwen Code",
        "qwen",
        "https://github.com/QwenLM/qwen-code",
    ),
    h(
        "crush",
        "Crush",
        "crush",
        "https://github.com/charmbracelet/crush",
    ),
    h(
        "letta",
        "Letta Code",
        "letta",
        "https://github.com/letta-ai/letta-code",
    ),
    h(
        "auggie",
        "Auggie",
        "auggie",
        "https://docs.augmentcode.com/cli/overview",
    ),
    h("amp", "Amp", "amp", "https://ampcode.com/manual"),
    h(
        "droid",
        "Factory Droid",
        "droid",
        "https://docs.factory.ai/cli/getting-started/quickstart",
    ),
];

pub fn builtin(name: &str) -> Option<&'static Known> {
    KNOWN.iter().find(|k| k.name == name)
}

/// Every harness name: built in plus configured.
pub fn known(config: &Config) -> Vec<String> {
    let mut v: Vec<String> = KNOWN.iter().map(|k| k.name.to_string()).collect();
    v.extend(config.harnesses.keys().cloned());
    v.sort();
    v.dedup();
    v
}

pub fn is_known(config: &Config, name: &str) -> bool {
    builtin(name).is_some() || config.harnesses.contains_key(name)
}

/// How to start a harness's sessions.
#[derive(Clone, Debug)]
pub struct Launch {
    pub command: Vec<String>,
    /// Matrix range, if any.
    pub supported: Option<String>,
    /// What to tell the user when the command is missing.
    pub install_hint: String,
}

/// The ACP command for `name`: `daemon.toml` first, then the built-in shim.
pub fn launch(config: &Config, name: &str) -> Result<Launch, RpcError> {
    let cfg = config.harnesses.get(name);
    let known = builtin(name);
    let acp = known.and_then(|k| k.acp.as_ref());
    let supported = cfg.and_then(|c| c.supported_versions.clone()).or_else(|| {
        acp.map(|a| a.supported.to_string())
            .filter(|s| !s.is_empty())
    });
    if let Some(cmd) = cfg.and_then(|c| c.command.clone()) {
        return Ok(Launch {
            command: cmd,
            supported,
            install_hint: format!("check [harnesses.{name}] command in daemon.toml"),
        });
    }
    match (known, acp) {
        (Some(k), Some(a)) => Ok(Launch {
            command: adapter_command(a),
            supported,
            install_hint: format!(
                "{} runs through its ACP adapter: {} ({})",
                k.display, a.install, a.install_url
            ),
        }),
        (Some(k), None) => Err(RpcError::new(
            codes::UNSUPPORTED,
            format!(
                "{} has no adapter in this daemon yet (cortadis-com/daemon#12); set [harnesses.{name}] command in daemon.toml to an ACP agent command to use it now",
                k.display
            ),
        )),
        (None, _) => Err(RpcError::new(
            codes::NOT_FOUND,
            format!("unknown harness {name:?}"),
        )),
    }
}

/// The adapter's command, or the first fallback on PATH when it is not.
fn adapter_command(a: &Acp) -> Vec<String> {
    let primary = || a.command.iter().map(|s| s.to_string()).collect();
    if a.fallbacks.is_empty() || a.command.first().is_some_and(|c| which(c).is_some()) {
        return primary();
    }
    a.fallbacks
        .iter()
        .find(|c| which(c).is_some())
        .map(|c| vec![c.to_string()])
        .unwrap_or_else(primary)
}

/// `cmd` on PATH (or as given, if it has a slash).
pub fn which(cmd: &str) -> Option<PathBuf> {
    let p = Path::new(cmd);
    if p.components().count() > 1 {
        return is_exe(p).then(|| p.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(cmd))
        .find(|c| is_exe(c))
}

#[cfg(unix)]
fn is_exe(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_exe(p: &Path) -> bool {
    p.is_file() || p.with_extension("exe").is_file() || p.with_extension("cmd").is_file()
}

// Versions.

pub type Version = (u64, u64, u64);

/// The first `X.Y[.Z]` in `s`.
pub fn parse_version(s: &str) -> Option<Version> {
    s.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .filter(|t| t.contains('.'))
        .find_map(|t| {
            let mut it = t.split('.').filter(|p| !p.is_empty());
            let a = it.next()?.parse().ok()?;
            let b = it.next()?.parse().ok()?;
            let c = it.next().and_then(|c| c.parse().ok()).unwrap_or(0);
            Some((a, b, c))
        })
}

/// `>=X.Y.Z, <A.B.C` (either side optional).
pub fn support(range: &str, version: &str) -> VersionSupport {
    let Some(v) = parse_version(version) else {
        return VersionSupport::Unknown;
    };
    for part in range.split(',').map(str::trim) {
        if let Some(min) = part.strip_prefix(">=").and_then(parse_version)
            && v < min
        {
            return VersionSupport::TooOld;
        }
        if let Some(max) = part.strip_prefix('<').and_then(parse_version)
            && v >= max
        {
            return VersionSupport::TooNew;
        }
    }
    VersionSupport::Supported
}

/// Why a version pauses agents, or None if it does not.
pub fn drift_message(name: &str, range: Option<&str>, version: &str) -> Option<String> {
    let range = range?;
    match support(range, version) {
        VersionSupport::TooNew => Some(format!(
            "{name} {version} is newer than this daemon supports ({range}); its agents are paused until the daemon is updated, or set [harnesses.{name}] supported_versions in daemon.toml to allow it"
        )),
        VersionSupport::TooOld => Some(format!(
            "{name} {version} is older than this daemon supports ({range}); update the harness"
        )),
        _ => None,
    }
}

/// `<path> --version`, first version-looking token. Runs only on request.
async fn version_of(path: &Path) -> Option<String> {
    let mut cmd = tokio::process::Command::new(path);
    cmd.arg("--version")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(10), cmd.output())
        .await
        .ok()?
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    parse_version(&text).map(|(a, b, c)| format!("{a}.{b}.{c}"))
}

// Detection.

fn base_info(config: &Config, name: &str) -> HarnessInfo {
    let known = builtin(name);
    let acp = known.and_then(|k| k.acp.as_ref());
    let launch = launch(config, name).ok();
    let configured = config.harnesses.get(name).is_some_and(|h| h.overrides());
    HarnessInfo {
        name: name.to_string(),
        display_name: known.map_or(name, |k| k.display).to_string(),
        protocol: if launch.is_some() {
            HarnessProtocol::Acp
        } else {
            HarnessProtocol::None
        },
        cli: known.map(|k| k.cli.to_string()),
        command: launch
            .as_ref()
            .map(|l| l.command.clone())
            .unwrap_or_default(),
        installed: false,
        cli_path: None,
        cli_version: None,
        ready: false,
        command_path: None,
        version: None,
        support: VersionSupport::Unknown,
        supported_versions: launch.and_then(|l| l.supported),
        signed_in: None,
        capabilities: None,
        install_url: acp
            .map(|a| a.install_url)
            .or(known.map(|k| k.install_url))
            .unwrap_or("")
            .to_string(),
        install_hint: acp.map(|a| a.install.to_string()),
        configured,
        enabled: config.harnesses.get(name).and_then(|h| h.enabled) != Some(false),
        token_env: crate::credentials::token_env(config, name),
        token_stored: false,
        note: None,
    }
}

/// Detect one harness. `probe` also starts it to ask about sign-in.
pub async fn detect(config: &Config, name: &str, probe: bool, cwd: &Path) -> HarnessInfo {
    let mut info = base_info(config, name);
    if let Some(cli) = &info.cli
        && let Some(p) = which(cli)
    {
        info.cli_version = version_of(&p).await;
        info.cli_path = Some(p.display().to_string());
        info.installed = true;
    }
    if let Some(first) = info.command.first().cloned() {
        if let Some(p) = which(&first) {
            info.ready = true;
            info.command_path = Some(p.display().to_string());
            if info.configured && info.cli.is_none() {
                info.installed = true;
            }
            // Configured commands may not take --version; only ask shims.
            if !info.configured || info.command.len() == 1 {
                info.version = version_of(&p).await;
            }
        } else {
            info.note = Some(match &info.install_hint {
                Some(hint) => format!("ACP adapter not installed: {hint}"),
                None => format!("{first} not found on PATH"),
            });
        }
    } else {
        info.note = Some("no adapter yet (cortadis-com/daemon#12)".into());
    }
    if probe && info.ready {
        match probe_acp(&info.command, cwd).await {
            Ok((caps, signed_in, version)) => {
                info.capabilities = Some(caps);
                info.signed_in = signed_in;
                if info.version.is_none() {
                    info.version = version;
                }
            }
            Err(e) => info.note = Some(format!("probe failed: {e}")),
        }
    }
    if let (Some(range), Some(v)) = (&info.supported_versions, &info.version) {
        info.support = support(range, v);
    }
    info
}

/// Turn a harness on or off in `daemon.toml` at `path`, keeping the rest of
/// the file (comments included) as it is.
pub fn write_enabled(path: &Path, name: &str, enabled: bool) -> Result<(), String> {
    let text = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if enabled {
        // Enabled is the default: drop the key, and the table if nothing is left.
        if let Some(hs) = doc.get_mut("harnesses").and_then(|t| t.as_table_like_mut()) {
            let empty = match hs.get_mut(name).and_then(|t| t.as_table_like_mut()) {
                Some(t) => {
                    t.remove("enabled");
                    t.is_empty()
                }
                None => false,
            };
            if empty {
                hs.remove(name);
            }
            if hs.is_empty() {
                doc.remove("harnesses");
            }
        }
    } else {
        let hs = doc
            .entry("harnesses")
            .or_insert_with(|| {
                let mut t = toml_edit::Table::new();
                t.set_implicit(true);
                toml_edit::Item::Table(t)
            })
            .as_table_like_mut()
            .ok_or("daemon.toml: harnesses is not a table")?;
        let h = hs
            .entry(name)
            .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
            .as_table_like_mut()
            .ok_or_else(|| format!("daemon.toml: harnesses.{name} is not a table"))?;
        h.insert("enabled", toml_edit::value(false));
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, doc.to_string()).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

pub async fn list(config: &Config, probe: bool, cwd: &Path) -> Vec<HarnessInfo> {
    let names = known(config);
    let tasks: Vec<_> = names
        .into_iter()
        .map(|n| {
            let config = config.clone();
            let cwd = cwd.to_path_buf();
            tokio::spawn(async move { detect(&config, &n, probe, &cwd).await })
        })
        .collect();
    let mut out = Vec::new();
    for t in tasks {
        if let Ok(i) = t.await {
            out.push(i);
        }
    }
    // Built-ins in #346 order, then configured extras by name.
    let order = |n: &str| KNOWN.iter().position(|k| k.name == n).unwrap_or(usize::MAX);
    out.sort_by(|a, b| {
        order(&a.name)
            .cmp(&order(&b.name))
            .then(a.name.cmp(&b.name))
    });
    out
}

pub fn capabilities(
    caps: &agent_client_protocol_schema::v1::AgentCapabilities,
) -> HarnessCapabilities {
    HarnessCapabilities {
        load_session: caps.load_session,
        resume_session: caps.session_capabilities.resume.is_some(),
        images: caps.prompt_capabilities.image,
        auth_status: caps.auth.status.is_some(),
    }
}

/// Start the ACP command, `initialize`, ask `auth/status` if offered, stop.
async fn probe_acp(
    command: &[String],
    cwd: &Path,
) -> Result<(HarnessCapabilities, Option<bool>, Option<String>), String> {
    use agent_client_protocol_schema::v1 as acp;
    let mut cmd = tokio::process::Command::new(&command[0]);
    cmd.args(&command[1..])
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let (peer, _incoming) = crate::acp::Peer::start(
        child.stdin.take().ok_or("no stdin")?,
        child.stdout.take().ok_or("no stdout")?,
    );
    let t = Duration::from_secs(30);
    let init: acp::InitializeResponse = peer
        .call(crate::acp::method::INITIALIZE, &initialize_request(), t)
        .await
        .map_err(|e| e.to_string())?;
    let caps = capabilities(&init.agent_capabilities);
    let mut signed_in = None;
    if caps.auth_status {
        let st: acp::AuthStatusResponse = peer
            .call(
                crate::acp::method::AUTH_STATUS,
                &acp::AuthStatusRequest::new(),
                t,
            )
            .await
            .map_err(|e| e.to_string())?;
        signed_in = match st.state {
            acp::AuthState::Authenticated | acp::AuthState::NotRequired => Some(true),
            acp::AuthState::Unauthenticated => Some(false),
            _ => None,
        };
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
    Ok((caps, signed_in, init.agent_info.map(|i| i.version)))
}

/// What the daemon sends as an ACP client: no file system or terminal
/// capabilities (the harness does its own, inside the sandbox); form
/// elicitation, so harness questions (Claude Code's AskUserQuestion, which
/// its shim disables otherwise; Codex's `request_user_input`) become
/// decisions.
pub fn initialize_request() -> agent_client_protocol_schema::v1::InitializeRequest {
    use agent_client_protocol_schema::ProtocolVersion;
    use agent_client_protocol_schema::v1 as acp;
    acp::InitializeRequest::new(ProtocolVersion::V1)
        .client_capabilities(acp::ClientCapabilities::new().elicitation(
            acp::ElicitationCapabilities::new().form(acp::ElicitationFormCapabilities::new()),
        ))
        .client_info(acp::Implementation::new(
            cortadis_daemon_protocol::FLAVOR.daemon_bin,
            env!("CARGO_PKG_VERSION"),
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twenty_known_with_links() {
        assert_eq!(KNOWN.len(), 20);
        for k in KNOWN {
            assert!(k.install_url.starts_with("https://"), "{}", k.name);
        }
        let c = Config::default();
        assert_eq!(
            launch(&c, "claude-code").unwrap().command,
            ["claude-agent-acp"]
        );
        assert_eq!(launch(&c, "codex").unwrap().command, ["codex-acp"]);
        assert_eq!(launch(&c, "aider").unwrap_err().code, codes::UNSUPPORTED);
        assert_eq!(launch(&c, "nope").unwrap_err().code, codes::NOT_FOUND);
    }

    #[test]
    fn versions_and_matrix() {
        assert_eq!(parse_version("0.120.1"), Some((0, 120, 1)));
        assert_eq!(
            parse_version("@agentclientprotocol/codex-acp 2.18.0"),
            Some((2, 18, 0))
        );
        assert_eq!(parse_version("2.1.358 (Claude Code)"), Some((2, 1, 358)));
        assert_eq!(parse_version("v1.2"), Some((1, 2, 0)));
        assert_eq!(parse_version("none"), None);
        let r = ">=2.0.0, <3.0.0";
        assert_eq!(support(r, "2.18.0"), VersionSupport::Supported);
        assert_eq!(support(r, "3.0.0"), VersionSupport::TooNew);
        assert_eq!(support(r, "1.9.9"), VersionSupport::TooOld);
        assert_eq!(support(r, "dev"), VersionSupport::Unknown);
        assert!(
            drift_message("codex", Some(r), "3.1.0")
                .unwrap()
                .contains("paused")
        );
        assert!(drift_message("codex", Some(r), "2.1.0").is_none());
        assert!(drift_message("codex", None, "9.0.0").is_none());
    }
}
