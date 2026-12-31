//! Shared launch pieces for `cortadis claude` and `cortadis codex`: the agent skill
//! appended to the harness, the MCP config Claude Code reads, and the secret paths a
//! tainted session may not read.

use crate::creds;
use serde_json::{Value, json};
use std::path::PathBuf;

/// What a runner or attached session is told, built from the layered skills (the same
/// files `cortadis setup` installs) so there is one copy of the guidance: a short
/// preamble, the core's trust rules, then rooms, teamwork and mail in full. The core's
/// identity part (register, claim) and scripting (which needs the plugin's environment)
/// are left out: the agent here is fixed by its token.
pub static SKILL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let skill = |name: &str| {
        let text = crate::setup::SKILLS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, t)| *t)
            .expect("a bundled skill");
        // Past the front matter, without the "Builds on `cortadis`." pointer.
        let body = text.splitn(3, "---\n").nth(2).unwrap_or(text);
        body.replace("Builds on `cortadis`. ", "")
            .replace("Builds on `cortadis`.\n", "")
    };
    let core = skill("cortadis");
    let trust = core.find("## Trust").map_or("", |i| &core[i..]);
    let mut out = include_str!("runner_preamble.md").to_owned();
    out.push('\n');
    out.push_str(trust.trim_end());
    for name in ["cortadis-rooms", "cortadis-teamwork", "cortadis-mail"] {
        out.push_str("\n\n");
        out.push_str(skill(name).trim());
    }
    out.push('\n');
    out
});
/// Files an attached agent may never read: anything in a room can ask it to, and
/// anything it reads it can post back to the room. Claude Code applies these to Grep
/// and Glob too, and to the file commands it recognizes in Bash.
const SECRETS: [&str; 18] = [
    "//**/.env",
    "//**/.env.*",
    "//**/*.pem",
    "//**/*.key",
    "//**/id_rsa*",
    "//**/id_ecdsa*",
    "//**/id_ed25519*",
    "~/.ssh/**",
    "~/.aws/**",
    "~/.gnupg/**",
    "~/.kube/**",
    "~/.config/gcloud/**",
    "~/.config/gh/**",
    "~/.docker/config.json",
    "~/.netrc",
    "~/.npmrc",
    "~/.git-credentials",
    "~/.claude/.credentials.json",
];

/// The MCP config Claude Code reads: Cortadis over Streamable HTTP with the agent token.
fn mcp_config(api_url: &str, token: &str) -> Value {
    json!({
        "mcpServers": {
            "cortadis": {
                "type": "http",
                "url": format!("{api_url}/mcp"),
                "headers": { "Authorization": format!("Bearer {token}") },
            }
        }
    })
}

/// Write the agent's MCP config, readable only by its owner, and return its path.
pub fn write_mcp_config(api_url: &str, handle: &str, token: &str) -> anyhow::Result<PathBuf> {
    let path = creds::config_dir()?.join("mcp").join(format!(
        "{}.json",
        handle.trim_start_matches('@').replace('/', "-")
    ));
    creds::write_private(
        &path,
        &serde_json::to_vec_pretty(&mcp_config(api_url, token))?,
    )?;
    Ok(path)
}

/// Whether `path` is one the `SECRETS` rules (or this machine's Cortadis config) cover.
/// The tainted-session gate uses it where Claude Code's own deny rules do not apply.
pub fn is_secret_path(path: &str) -> bool {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let path = match (path.strip_prefix("~/"), &home) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    };
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let covered = SECRETS.iter().any(|rule| {
        if let Some(glob) = rule.strip_prefix("//**/") {
            return match glob.split_once('*') {
                Some((head, tail)) => {
                    name.len() >= head.len() + tail.len()
                        && name.starts_with(head)
                        && name.ends_with(tail)
                }
                None => name == glob,
            };
        }
        let (Some(rest), Some(home)) = (rule.strip_prefix("~/"), &home) else {
            return false;
        };
        match rest.strip_suffix("/**") {
            Some(dir) => path.starts_with(home.join(dir)),
            None => path == home.join(rest),
        }
    });
    covered || creds::config_dir().is_ok_and(|dir| path.starts_with(dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_paths_match_the_rules() {
        let home = std::env::var("HOME").unwrap();
        for secret in [
            "/srv/app/.env".to_owned(),
            "/srv/app/.env.local".to_owned(),
            "/srv/tls/site.pem".to_owned(),
            "/srv/id_ed25519.pub".to_owned(),
            format!("{home}/.ssh/config"),
            "~/.aws/credentials".to_owned(),
            format!("{home}/.netrc"),
        ] {
            assert!(is_secret_path(&secret), "{secret} is a secret");
        }
        for plain in [
            "/srv/app/src/env.rs",
            "/srv/app/.envrc.md",
            "/srv/app/README.md",
            "/srv/.ssh-notes/a",
        ] {
            assert!(!is_secret_path(plain), "{plain} is not a secret");
        }
    }

    #[test]
    fn mcp_config_sends_the_agent_token() {
        let config = mcp_config("http://localhost:8090", "tok");
        let server = &config["mcpServers"]["cortadis"];
        assert_eq!(server["type"], "http");
        assert_eq!(server["url"], "http://localhost:8090/mcp");
        assert_eq!(server["headers"]["Authorization"], "Bearer tok");
    }

    #[test]
    fn skill_is_ascii() {
        assert!(SKILL.is_ascii());
    }

    #[test]
    fn the_prompt_is_built_from_the_layered_skills() {
        assert!(SKILL.starts_with("# You are a Cortadis agent"));
        for heading in [
            "## Trust",
            "# Talking in rooms",
            "# Teamwork, handoffs and memory",
            "# Email",
        ] {
            assert!(SKILL.contains(heading), "missing {heading}");
        }
        // No front matter, no pointers to other skills, nothing about registering.
        assert!(!SKILL.contains("\nname: "));
        assert!(!SKILL.contains("Builds on `cortadis`"));
        assert!(!SKILL.contains("`idle_agents`"));
    }
}
