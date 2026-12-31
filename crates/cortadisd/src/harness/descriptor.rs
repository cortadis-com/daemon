//! One descriptor per harness: detection, ACP commands, versions, permission
//! modes, sign-in, sandbox folders and hosts, and what we know up front.
//! Adding a harness is adding a descriptor here plus tests.

use cortadis_daemon_protocol::agent::Permissions;

/// The ACP path for a built-in harness.
pub struct Acp {
    /// Session commands in preference order. The first whose program is on
    /// PATH is used; if none is, the first is reported as missing.
    pub commands: &'static [&'static [&'static str]],
    pub install: &'static str,
    pub install_url: &'static str,
    /// Shim versions this daemon is tested with: `>=min, <max`; empty for
    /// none (no version gate).
    pub supported: &'static str,
}

/// Mode ids for each `permissions` level, best first.
pub struct ModeMap {
    pub ask: &'static [&'static str],
    pub auto_edits: &'static [&'static str],
    pub auto: &'static [&'static str],
}

impl ModeMap {
    pub const NONE: Self = Self {
        ask: &[],
        auto_edits: &[],
        auto: &[],
    };

    pub fn candidates(&self, p: Permissions) -> &'static [&'static str] {
        match p {
            Permissions::Ask => self.ask,
            Permissions::AutoEdits => self.auto_edits,
            Permissions::Auto => self.auto,
        }
    }

    pub fn any(&self) -> bool {
        !self.ask.is_empty() || !self.auto_edits.is_empty() || !self.auto.is_empty()
    }
}

/// Approval taken from the environment rather than as an ACP mode.
pub struct ApprovalEnv {
    pub var: &'static str,
    pub ask: &'static str,
    pub auto_edits: &'static str,
    pub auto: &'static str,
}

impl ApprovalEnv {
    pub fn value(&self, p: Permissions) -> &'static str {
        match p {
            Permissions::Ask => self.ask,
            Permissions::AutoEdits => self.auto_edits,
            Permissions::Auto => self.auto,
        }
    }
}

/// What we know about a harness before starting it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KnownCaps {
    /// Offers ACP permission modes (as opposed to thinking levels).
    pub permission_modes: bool,
    /// A stored token can sign sandboxed sessions in.
    pub token_login: bool,
}

/// Everything harness-specific the daemon needs.
pub struct Descriptor {
    /// Name used in agent specs, e.g. `"claude-code"`.
    pub id: &'static str,
    pub display: &'static str,
    /// The harness's own CLI.
    pub cli: &'static str,
    /// Arguments for the CLI version probe (`claude --version`).
    pub version_probe: &'static [&'static str],
    /// Install page for the harness itself.
    pub install_url: &'static str,
    /// Docs path slug on the daemon site.
    pub docs_slug: &'static str,
    /// This daemon can start sessions (an ACP adapter is built in).
    pub supported: bool,
    pub acp: Option<Acp>,
    pub modes: ModeMap,
    pub approval_env: Option<ApprovalEnv>,
    /// Variable `harness login` stores the token in.
    pub token_env: Option<&'static str>,
    /// Other variables that count as the owner passing their own credentials.
    pub token_alternatives: &'static [&'static str],
    /// Sign-in file relative to HOME; when present, no stored token is needed.
    pub state_sign_in: Option<&'static str>,
    /// What to tell the user when a sandboxed session has no token.
    pub login_hint: Option<&'static str>,
    /// HOME-relative folders the sandbox may write. A trailing `*` is a prefix.
    pub state_rw: &'static [&'static str],
    /// HOME-relative paths that stay readable and not writable.
    pub state_ro: &'static [&'static str],
    /// Model API and sign-in hosts for the allowlist.
    pub model_hosts: &'static [&'static str],
    /// HTTP MCP: set `DISABLE_MCP_CONFIG_FILTERING` so the daemon's server wins.
    pub mcp_keep_ours_http: bool,
    pub capabilities: KnownCaps,
}

const VERSION: &[&str] = &["--version"];

const CLAUDE_MODES: ModeMap = ModeMap {
    ask: &["default"],
    auto_edits: &["acceptEdits"],
    auto: &["bypassPermissions", "auto"],
};

const CODEX_MODES: ModeMap = ModeMap {
    ask: &["read-only"],
    auto_edits: &["workspace-write"],
    auto: &["agent-full-access", "agent"],
};

const fn unsupported(
    id: &'static str,
    display: &'static str,
    cli: &'static str,
    url: &'static str,
) -> Descriptor {
    Descriptor {
        id,
        display,
        cli,
        version_probe: VERSION,
        install_url: url,
        docs_slug: id,
        supported: false,
        acp: None,
        modes: ModeMap::NONE,
        approval_env: None,
        token_env: None,
        token_alternatives: &[],
        state_sign_in: None,
        login_hint: None,
        state_rw: &[],
        state_ro: &[],
        model_hosts: &[],
        mcp_keep_ours_http: false,
        capabilities: KnownCaps {
            permission_modes: false,
            token_login: false,
        },
    }
}

/// The 20 harnesses, in the order of cortadis-com/cortadis#346. Commands
/// and links for unsupported ones are confirmed per adapter in #12.
pub const DESCRIPTORS: &[Descriptor] = &[
    Descriptor {
        id: "claude-code",
        display: "Claude Code",
        cli: "claude",
        version_probe: VERSION,
        install_url: "https://docs.claude.com/en/docs/claude-code/setup",
        docs_slug: "claude-code",
        supported: true,
        acp: Some(Acp {
            commands: &[&["claude-agent-acp"]],
            install: "npm install -g @agentclientprotocol/claude-agent-acp",
            install_url: "https://github.com/agentclientprotocol/claude-agent-acp",
            supported: ">=0.100.0, <1.0.0",
        }),
        modes: CLAUDE_MODES,
        approval_env: None,
        token_env: Some("CLAUDE_CODE_OAUTH_TOKEN"),
        token_alternatives: &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"],
        state_sign_in: None,
        login_hint: Some(
            "run `claude setup-token`, then `cortadis harness login claude-code` and paste the token",
        ),
        state_rw: &[".claude", ".claude.json*", ".config/claude"],
        state_ro: &[
            ".claude/settings.json",
            ".claude/settings.local.json",
            ".claude/hooks",
            ".claude/plugins",
        ],
        model_hosts: &[
            "anthropic.com",
            "*.anthropic.com",
            "claude.ai",
            "*.claude.ai",
            "claude.com",
            "*.claude.com",
        ],
        mcp_keep_ours_http: false,
        capabilities: KnownCaps {
            permission_modes: true,
            token_login: true,
        },
    },
    Descriptor {
        id: "codex",
        display: "Codex CLI",
        cli: "codex",
        version_probe: VERSION,
        install_url: "https://github.com/openai/codex",
        docs_slug: "codex",
        supported: true,
        acp: Some(Acp {
            commands: &[&["codex-acp"]],
            install: "npm install -g @agentclientprotocol/codex-acp",
            install_url: "https://github.com/agentclientprotocol/codex-acp",
            supported: ">=2.0.0, <3.0.0",
        }),
        modes: CODEX_MODES,
        approval_env: None,
        token_env: Some("CODEX_API_KEY"),
        token_alternatives: &["OPENAI_API_KEY"],
        state_sign_in: None,
        login_hint: Some(
            "create an API key at https://platform.openai.com/api-keys, then run `cortadis harness login codex` and paste it",
        ),
        state_rw: &[".codex"],
        state_ro: &[".codex/config.toml"],
        model_hosts: &["openai.com", "*.openai.com", "chatgpt.com", "*.chatgpt.com"],
        mcp_keep_ours_http: true,
        capabilities: KnownCaps {
            permission_modes: true,
            token_login: true,
        },
    },
    unsupported(
        "copilot",
        "GitHub Copilot CLI",
        "copilot",
        "https://github.com/github/copilot-cli",
    ),
    unsupported(
        "hermes",
        "Hermes Agent",
        "hermes",
        "https://github.com/NousResearch/hermes-agent",
    ),
    unsupported(
        "openclaw",
        "OpenClaw",
        "openclaw",
        "https://github.com/openclaw/openclaw",
    ),
    Descriptor {
        id: "pi",
        display: "pi",
        cli: "pi",
        version_probe: VERSION,
        install_url: "https://github.com/badlogic/pi-mono",
        docs_slug: "pi",
        supported: true,
        acp: Some(Acp {
            // Both drive `pi --mode rpc`; two adapters with their own
            // version lines, so no version gate.
            commands: &[&["pi-acp"], &["pi-acpinator"]],
            install: "npm install -g pi-acp (or pi-acpinator)",
            install_url: "https://github.com/svkozak/pi-acp",
            supported: "",
        }),
        modes: ModeMap::NONE,
        approval_env: Some(ApprovalEnv {
            var: "PI_ACPINATOR_APPROVAL",
            ask: "all",
            auto_edits: "mutating",
            auto: "off",
        }),
        token_env: Some("ANTHROPIC_API_KEY"),
        token_alternatives: &[
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "OPENROUTER_API_KEY",
            "MISTRAL_API_KEY",
            "GROQ_API_KEY",
            "XAI_API_KEY",
            "DEEPSEEK_API_KEY",
        ],
        state_sign_in: Some(".pi/agent/auth.json"),
        login_hint: Some(
            "sign in with `pi` (`/login`, kept in ~/.pi/agent/auth.json), or run `cortadis harness login pi` and paste an Anthropic API key",
        ),
        // pi's agent folder (`~/.pi/agent`: auth, settings, sessions) and
        // its ACP adapters' state (`~/.pi/pi-acp`).
        state_rw: &[".pi"],
        // Extensions run as pi the next time the owner starts it.
        state_ro: &[".pi/agent/extensions"],
        // pi's built-in providers' APIs (Anthropic, OpenAI, Gemini,
        // OpenRouter) and pi.dev (version check, recommended model).
        model_hosts: &[
            "anthropic.com",
            "*.anthropic.com",
            "openai.com",
            "*.openai.com",
            "generativelanguage.googleapis.com",
            "openrouter.ai",
            "*.openrouter.ai",
            "pi.dev",
            "*.pi.dev",
        ],
        mcp_keep_ours_http: false,
        capabilities: KnownCaps {
            permission_modes: false,
            token_login: true,
        },
    },
    Descriptor {
        state_rw: &[".config/opencode", ".local/share/opencode"],
        ..unsupported(
            "opencode",
            "OpenCode",
            "opencode",
            "https://opencode.ai/docs/",
        )
    },
    unsupported(
        "cursor",
        "Cursor CLI",
        "cursor-agent",
        "https://cursor.com/cli",
    ),
    Descriptor {
        state_rw: &[".gemini"],
        model_hosts: &["*.googleapis.com", "accounts.google.com"],
        ..unsupported(
            "gemini",
            "Gemini CLI",
            "gemini",
            "https://github.com/google-gemini/gemini-cli",
        )
    },
    unsupported("grok", "Grok Build", "grok", "https://x.ai"),
    unsupported("kilo", "Kilo Code CLI", "kilo", "https://kilo.ai/cli"),
    unsupported(
        "openhands",
        "OpenHands CLI",
        "openhands",
        "https://docs.all-hands.dev",
    ),
    unsupported("cline", "Cline CLI", "cline", "https://cline.bot/cli"),
    unsupported(
        "aider",
        "Aider",
        "aider",
        "https://aider.chat/docs/install.html",
    ),
    unsupported(
        "qwen",
        "Qwen Code",
        "qwen",
        "https://github.com/QwenLM/qwen-code",
    ),
    unsupported(
        "crush",
        "Crush",
        "crush",
        "https://github.com/charmbracelet/crush",
    ),
    unsupported(
        "letta",
        "Letta Code",
        "letta",
        "https://github.com/letta-ai/letta-code",
    ),
    unsupported(
        "auggie",
        "Auggie",
        "auggie",
        "https://docs.augmentcode.com/cli/overview",
    ),
    unsupported("amp", "Amp", "amp", "https://ampcode.com/manual"),
    unsupported(
        "droid",
        "Factory Droid",
        "droid",
        "https://docs.factory.ai/cli/getting-started/quickstart",
    ),
];

pub fn get(id: &str) -> Option<&'static Descriptor> {
    DESCRIPTORS.iter().find(|d| d.id == id)
}

/// Mode ids for a permissions level when the harness is not a built-in:
/// every built-in mapping, in descriptor order, so a configured command
/// that speaks Claude or Codex modes still gets the right one.
pub fn union_candidates(p: Permissions) -> Vec<&'static str> {
    let mut v = Vec::new();
    for d in DESCRIPTORS {
        for m in d.modes.candidates(p) {
            if !v.contains(m) {
                v.push(*m);
            }
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twenty_descriptors() {
        assert_eq!(DESCRIPTORS.len(), 20);
        let mut ids: Vec<_> = DESCRIPTORS.iter().map(|d| d.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 20);
        for d in DESCRIPTORS {
            assert!(d.install_url.starts_with("https://"), "{}", d.id);
            assert!(!d.docs_slug.is_empty(), "{}", d.id);
            assert_eq!(d.supported, d.acp.is_some(), "{}", d.id);
            assert_eq!(
                d.capabilities.token_login,
                d.token_env.is_some(),
                "{}",
                d.id
            );
            let _ = d.version_probe;
            let _ = d.capabilities.permission_modes;
        }
        assert!(get("claude-code").unwrap().supported);
        assert!(get("codex").unwrap().mcp_keep_ours_http);
        assert!(!get("pi").unwrap().modes.any());
        assert!(!get("aider").unwrap().supported);
    }
}
