//! Harness sign-in tokens for sandboxed sessions. The sandbox hides the
//! Keychain (and every other credential store), so a harness running at
//! tier 1 or 2 signs in with a token the owner stores once with
//! `harness.login` (`cortadis harness login <name>`). The daemon keeps it in
//! its own keychain entry and passes only that token, as one environment
//! variable, to the harness process of each session. It is never logged,
//! never returned over the API, and redacted from session output.

use std::borrow::Cow;
use std::sync::Mutex;

use cortadis_daemon_protocol::agent::{AgentSpec, Isolation};
use cortadis_daemon_protocol::rpc::{RpcError, codes};

use crate::config::Config;
use crate::daemon::Daemon;

/// The variable a built-in harness reads its token from.
fn builtin_env(harness: &str) -> Option<&'static str> {
    match harness {
        // A long-lived OAuth token from `claude setup-token`.
        "claude-code" => Some("CLAUDE_CODE_OAUTH_TOKEN"),
        // An OpenAI API key; codex-acp offers it as an auth method and
        // `codex` reads it for non-interactive runs.
        "codex" => Some("CODEX_API_KEY"),
        // pi reads each provider's own key; Anthropic's is the one stored.
        "pi" => Some("ANTHROPIC_API_KEY"),
        _ => None,
    }
}

/// Other variables the harness signs in with. When the spec sets one of
/// these (or the token variable) itself, the owner is passing their own
/// credentials and no stored token is needed.
fn alternatives(harness: &str) -> &'static [&'static str] {
    match harness {
        "claude-code" => &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"],
        "codex" => &["OPENAI_API_KEY"],
        "pi" => &[
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "OPENROUTER_API_KEY",
            "MISTRAL_API_KEY",
            "GROQ_API_KEY",
            "XAI_API_KEY",
            "DEEPSEEK_API_KEY",
        ],
        _ => &[],
    }
}

/// A sign-in file the harness keeps in its own (sandbox-writable) state,
/// relative to HOME: when it exists, no stored token is needed.
fn state_sign_in(harness: &str) -> Option<&'static str> {
    match harness {
        // `pi /login` and saved API keys.
        "pi" => Some(".pi/agent/auth.json"),
        _ => None,
    }
}

/// The variable the stored token goes in: `[harnesses.<name>] token_env`
/// in `daemon.toml`, else the built-in one.
pub fn token_env(config: &Config, harness: &str) -> Option<String> {
    config
        .harnesses
        .get(harness)
        .and_then(|h| h.token_env.clone())
        .or_else(|| builtin_env(harness).map(str::to_string))
}

/// Every token variable, so sandboxed processes never inherit one from the
/// daemon's own environment.
pub fn all_envs(config: &Config) -> Vec<String> {
    let mut v: Vec<String> = ["claude-code", "codex", "pi"]
        .iter()
        .flat_map(|h| {
            builtin_env(h)
                .into_iter()
                .chain(alternatives(h).iter().copied())
        })
        .map(str::to_string)
        .collect();
    v.extend(
        config
            .harnesses
            .values()
            .filter_map(|h| h.token_env.clone()),
    );
    v.sort();
    v.dedup();
    v
}

/// What to run to store a token.
pub fn hint(harness: &str) -> String {
    match harness {
        "claude-code" => "run `claude setup-token`, then `cortadis harness login claude-code` and paste the token".into(),
        "codex" => "create an API key at https://platform.openai.com/api-keys, then run `cortadis harness login codex` and paste it".into(),
        "pi" => "sign in with `pi` (`/login`, kept in ~/.pi/agent/auth.json), or run `cortadis harness login pi` and paste an Anthropic API key".into(),
        other => format!("run `cortadis harness login {other}` and paste the token"),
    }
}

fn key(harness: &str) -> String {
    format!("harness/{harness}")
}

/// Every keychain entry the daemon may hold for harness tokens.
pub fn keychain_entries(config: &Config) -> Vec<String> {
    crate::harness::known(config)
        .iter()
        .map(|h| key(h))
        .collect()
}

fn keychain_err(e: impl std::fmt::Display) -> RpcError {
    RpcError::new(
        codes::INTERNAL_ERROR,
        format!("daemon keychain ({}): {e}", crate::secrets::SERVICE),
    )
}

/// `harness.login`: check and store `token`.
pub fn store(d: &Daemon, harness: &str, token: &str) -> Result<(), RpcError> {
    if token_env(&d.config, harness).is_none() {
        return Err(RpcError::new(
            codes::UNSUPPORTED,
            format!(
                "harness {harness} takes no token from the daemon; set [harnesses.{harness}] token_env in daemon.toml to the variable it reads"
            ),
        ));
    }
    let token = token.trim();
    if token.len() < 8 || token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(RpcError::new(
            codes::INVALID_PARAMS,
            "that does not look like a token (expected one line, at least 8 characters, no spaces)",
        ));
    }
    d.secrets.set(&key(harness), token).map_err(keychain_err)?;
    d.redact.add(token);
    log::info!("harness {harness}: sign-in token stored");
    Ok(())
}

/// `harness.logout`.
pub fn forget(d: &Daemon, harness: &str) -> Result<(), RpcError> {
    d.secrets.delete(&key(harness)).map_err(keychain_err)?;
    log::info!("harness {harness}: sign-in token removed");
    Ok(())
}

/// A token is stored for `harness`.
pub fn stored(d: &Daemon, harness: &str) -> bool {
    matches!(d.secrets.get(&key(harness)), Ok(Some(_)))
}

/// The variable and token a session of `spec` gets, or why it cannot start.
/// Sandboxed sessions (tier 1 and 2) of a harness that takes a token need
/// one stored, unless the spec passes its own credentials in `env`.
/// Unsandboxed sessions run as the owner and use the harness's own sign-in.
pub fn for_session(d: &Daemon, spec: &AgentSpec) -> Result<Option<(String, String)>, RpcError> {
    if spec.isolation == Isolation::None {
        return Ok(None);
    }
    let Some(var) = token_env(&d.config, &spec.harness) else {
        return Ok(None);
    };
    if spec.env.contains_key(&var)
        || alternatives(&spec.harness)
            .iter()
            .any(|k| spec.env.contains_key(*k))
    {
        return Ok(None);
    }
    let token = d.secrets.get(&key(&spec.harness)).map_err(keychain_err)?;
    if token.is_none()
        && let Some(rel) = state_sign_in(&spec.harness)
        && std::env::var_os("HOME").is_some_and(|h| std::path::Path::new(&h).join(rel).is_file())
    {
        return Ok(None);
    }
    match token {
        Some(token) => {
            d.redact.add(&token);
            Ok(Some((var, token)))
        }
        None => Err(RpcError::new(
            codes::HARNESS_NOT_SIGNED_IN,
            format!(
                "harness {} has no sign-in token for sandboxed sessions (the sandbox hides the Keychain): {}",
                spec.harness,
                hint(&spec.harness)
            ),
        )),
    }
}

/// Tokens the daemon has handed out or stored, replaced in session output.
#[derive(Default)]
pub struct Redactor {
    secrets: Mutex<Vec<String>>,
}

pub const REDACTED: &str = "[redacted]";

impl Redactor {
    pub fn add(&self, secret: &str) {
        if secret.len() < 8 {
            return;
        }
        let mut v = self.secrets.lock().unwrap_or_else(|e| e.into_inner());
        if !v.iter().any(|s| s == secret) {
            v.push(secret.to_string());
        }
    }

    pub fn apply<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let v = self.secrets.lock().unwrap_or_else(|e| e.into_inner());
        if !v.iter().any(|s| text.contains(s.as_str())) {
            return Cow::Borrowed(text);
        }
        let mut out = text.to_string();
        for s in v.iter() {
            out = out.replace(s.as_str(), REDACTED);
        }
        Cow::Owned(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts() {
        let r = Redactor::default();
        assert_eq!(r.apply("a sk-test-123456 b"), "a sk-test-123456 b");
        r.add("sk-test-123456");
        r.add("short");
        assert_eq!(r.apply("a sk-test-123456 b"), "a [redacted] b");
        assert_eq!(r.apply("short"), "short");
    }

    #[test]
    fn envs() {
        let c = Config::default();
        assert_eq!(
            token_env(&c, "claude-code").as_deref(),
            Some("CLAUDE_CODE_OAUTH_TOKEN")
        );
        assert_eq!(token_env(&c, "codex").as_deref(), Some("CODEX_API_KEY"));
        assert_eq!(token_env(&c, "gemini"), None);
        assert!(all_envs(&c).contains(&"OPENAI_API_KEY".to_string()));
        assert!(hint("claude-code").contains("claude setup-token"));
    }
}
