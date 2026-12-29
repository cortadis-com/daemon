//! Harness commands. Until the ACP adapters land, a harness is a command
//! started in the agent's workdir that takes prompts on stdin as JSON lines:
//! `{"type":"prompt","text":"..."}`.

use crate::config::Config;

/// Built-in harnesses and their default commands (names to confirm per adapter).
pub const BUILTIN: &[(&str, &str)] = &[
    ("claude-code", "claude"),
    ("codex", "codex"),
    ("copilot", "copilot"),
    ("hermes", "hermes"),
    ("openclaw", "openclaw"),
    ("pi", "pi"),
    ("opencode", "opencode"),
    ("cursor", "cursor-agent"),
    ("gemini", "gemini"),
    ("grok", "grok"),
    ("kilo", "kilo"),
    ("openhands", "openhands"),
    ("cline", "cline"),
    ("aider", "aider"),
    ("qwen", "qwen"),
    ("crush", "crush"),
    ("letta", "letta"),
    ("auggie", "auggie"),
    ("amp", "amp"),
    ("droid", "droid"),
];

/// The command for `harness`, or None if the daemon does not know it.
pub fn command(config: &Config, harness: &str) -> Option<Vec<String>> {
    if let Some(h) = config.harnesses.get(harness) {
        return Some(h.command.clone());
    }
    BUILTIN
        .iter()
        .find(|(n, _)| *n == harness)
        .map(|(_, c)| vec![c.to_string()])
}

pub fn known(config: &Config) -> Vec<String> {
    let mut v: Vec<String> = BUILTIN.iter().map(|(n, _)| n.to_string()).collect();
    v.extend(config.harnesses.keys().cloned());
    v.sort();
    v.dedup();
    v
}

pub fn prompt_line(text: &str) -> String {
    let text = serde_json::to_string(text).unwrap_or_default();
    format!("{{\"type\":\"prompt\",\"text\":{text}}}\n")
}
