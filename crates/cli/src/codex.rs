//! `cortadis codex`: launch Codex interactively as one of your agents. Codex takes
//! everything as `-c key=value` overrides, so nothing is written into `~/.codex`:
//!
//! - Cortadis as an MCP server. Its bearer header comes from `cortadis hook mcp-headers`,
//!   which reads the stored agent token, so the token is never in Codex's environment
//!   (Codex hands its environment to every command the agent runs) or on a command line.
//!   Its tools are approved up front.
//! - The agent skill as developer instructions, on top of Codex's own.
//! - Hooks, the same `cortadis hook` commands Claude Code runs. Codex gives them the same
//!   input (`session_id`, `tool_name`, `tool_input`) and honours the same decisions.
//!
//! Codex runs a hook only once a person has reviewed it (`/hooks`), so an attached session
//! asks for that once.
//!
//! Checked against codex-cli 0.179.

use crate::Ctx;
use crate::agents;
use crate::harness::hook_command;
use crate::hooks::GATE_TIMEOUT;
use crate::lock;
use crate::runner::SKILL;
use crate::status;
use crate::ui;
use anyhow::Context;
use std::os::unix::process::CommandExt;
use std::process::Command;

/// `SessionEnd` hooks get at most this long in Codex.
const SESSION_END_TIMEOUT: u64 = 3;

/// A TOML basic string. JSON's string escapes are all valid TOML ones; DEL is the one
/// character TOML wants escaped that JSON leaves as it is.
fn toml_str(s: &str) -> String {
    serde_json::to_string(s)
        .expect("a string always serializes")
        .replace('\u{7f}', "\\u007f")
}

fn set(key: &str, value: impl AsRef<str>) -> [String; 2] {
    ["-c".to_owned(), format!("{key}={}", value.as_ref())]
}

/// One hook handler: the command and how long Codex waits for it.
struct Handler {
    command: String,
    timeout: u64,
}

fn handler(command: String, timeout: u64) -> Handler {
    Handler { command, timeout }
}

/// `-c hooks.<event>=[...]`, one matcher group per entry. Codex only fires a tool hook
/// whose group names a matcher, so tool events always get one.
fn hooks(event: &str, groups: &[(Option<&str>, Vec<Handler>)]) -> [String; 2] {
    let groups: Vec<String> = groups
        .iter()
        .map(|(matcher, handlers)| {
            let handlers: Vec<String> = handlers
                .iter()
                .map(|h| {
                    format!(
                        "{{type = \"command\", command = {}, timeout = {}}}",
                        toml_str(&h.command),
                        h.timeout
                    )
                })
                .collect();
            let matcher =
                matcher.map_or_else(String::new, |m| format!("matcher = {}, ", toml_str(m)));
            format!("{{{matcher}hooks = [{}]}}", handlers.join(", "))
        })
        .collect();
    set(
        &format!("hooks.{event}"),
        format!("[{}]", groups.join(", ")),
    )
}

/// Cortadis as an MCP server, its header from `headers_helper` and its tools approved.
fn mcp(api_url: &str, headers_helper: &str) -> Vec<String> {
    let mut args = Vec::new();
    args.extend(set(
        "mcp_servers.cortadis.url",
        toml_str(&format!("{api_url}/mcp")),
    ));
    args.extend(set(
        "mcp_servers.cortadis.http_headers_helper",
        toml_str(headers_helper),
    ));
    args.extend(set(
        "mcp_servers.cortadis.default_tools_approval_mode",
        toml_str("approve"),
    ));
    args
}

fn instructions() -> [String; 2] {
    set("developer_instructions", toml_str(&SKILL))
}

/// Replace this process with `codex`, as the agent, so the terminal behaves exactly as it
/// does there. Cortadis tools are approved; everything else keeps your own Codex settings.
pub async fn launch(ctx: &Ctx, raw_handle: &str, args: &[String]) -> anyhow::Result<()> {
    if existing_link() {
        anyhow::bail!(
            "Codex already has a `cortadis` MCP server configured, so this session would be \
             linked twice. Remove it first:\n  codex mcp remove cortadis\nThen run `cortadis \
             codex` again."
        );
    }
    let (handle, _cred) = agents::token_for(ctx, raw_handle).await?;
    // Held by `codex` itself once this process becomes it.
    let lock = lock::acquire(&handle, "cortadis codex")?;
    lock.keep_across_exec()?;
    let exe = std::env::current_exe().context("can't find the cortadis binary")?;
    let exe = exe.display().to_string();

    let mut codex = Command::new("codex");
    if status::is_dev(&ctx.api_url) {
        let state = status::reachability(&ctx.api_url).await;
        status::show(&ctx.api_url, &handle, state);
        eprintln!("{}", status::line(&handle, state));
        if let Some(tty) = status::own_tty() {
            codex.env(status::TTY_ENV, tty);
        }
    } else {
        crate::err!(
            "{}",
            ui::info(format!("Starting Codex as {}", ui::handle(&handle)))
        );
    }
    crate::err!(
        "{}",
        ui::info(
            "Codex runs the Cortadis hooks (inbox, presence, approvals) once you trust them: \
             open /hooks the first time."
        )
    );
    let err = codex
        .args(launch_args(
            &exe,
            &ctx.api_url,
            &ctx.socket_url,
            &handle,
            args,
        ))
        .exec();
    Err(err).context("couldn't start `codex`; is Codex installed and on PATH?")
}

/// Whether Codex already has a `cortadis` server in its own config. The overrides here
/// would merge into it rather than replace it.
fn existing_link() -> bool {
    Command::new("codex")
        .args(["mcp", "get", "cortadis"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// `codex` arguments for an attached session: Cortadis next to your other MCP servers, the
/// skill as developer instructions, the hooks, then whatever you passed. There is no
/// listener: Codex has no hook that wakes an idle session, so new messages arrive with
/// your next prompt.
pub fn launch_args(
    exe: &str,
    api_url: &str,
    socket_url: &str,
    handle: &str,
    extra: &[String],
) -> Vec<String> {
    let hook = |name: &str| hook_command(exe, api_url, socket_url, name, handle);
    let mut args = mcp(api_url, &hook("mcp-headers"));
    args.extend(instructions());
    args.extend(hooks(
        "SessionStart",
        &[(None, vec![handler(hook("start"), 10)])],
    ));
    args.extend(hooks(
        "UserPromptSubmit",
        &[(
            None,
            vec![handler(format!("{} --codex", hook("inbox")), 10)],
        )],
    ));
    args.extend(hooks(
        "PreToolUse",
        &[
            (Some(".*"), vec![handler(hook("typing"), 10)]),
            (
                Some("Bash|apply_patch"),
                vec![handler(hook("gate"), GATE_TIMEOUT.as_secs())],
            ),
        ],
    ));
    args.extend(hooks(
        "PostToolUse",
        &[(Some("mcp__cortadis__.*"), vec![handler(hook("taint"), 10)])],
    ));
    args.extend(hooks(
        "SessionEnd",
        &[(None, vec![handler(hook("exit"), SESSION_END_TIMEOUT)])],
    ));
    args.extend(extra.iter().cloned());
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value<'a>(args: &'a [String], key: &str) -> &'a str {
        let prefix = format!("{key}=");
        args.iter()
            .find_map(|a| a.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("no -c {key}"))
    }

    #[test]
    fn toml_strings_escape_what_toml_needs() {
        assert_eq!(toml_str("a \"b\" \\ c\nd"), r#""a \"b\" \\ c\nd""#);
        assert_eq!(toml_str("\u{7f}"), "\"\\u007f\"");
        let parsed: toml::Value = toml::from_str(&format!("k = {}", toml_str(&SKILL))).unwrap();
        assert_eq!(parsed["k"].as_str(), Some(SKILL.as_str()));
    }

    #[test]
    fn attached_sessions_get_mcp_the_skill_and_the_hooks() {
        let args = launch_args(
            "/a b/cortadis",
            "http://x",
            "ws://y",
            "@me/cx",
            &["--search".into()],
        );
        let cmd = |name: &str| {
            format!("'/a b/cortadis' --api 'http://x' --socket 'ws://y' hook {name} '@me/cx'")
        };
        assert_eq!(
            value(&args, "mcp_servers.cortadis.http_headers_helper"),
            toml_str(&cmd("mcp-headers"))
        );
        assert!(
            !args
                .iter()
                .any(|a| a.starts_with("mcp_servers.cortadis.required="))
        );
        assert_eq!(value(&args, "developer_instructions"), toml_str(&SKILL));
        let hook = |event: &str| -> toml::Value {
            toml::from_str(&format!("h = {}", value(&args, &format!("hooks.{event}")))).unwrap()
        };
        let command = |v: &toml::Value| v["hooks"][0]["command"].as_str().unwrap().to_owned();
        assert_eq!(command(&hook("SessionStart")["h"][0]), cmd("start"));
        assert_eq!(
            command(&hook("UserPromptSubmit")["h"][0]),
            format!("{} --codex", cmd("inbox"))
        );
        let pre = hook("PreToolUse");
        assert_eq!(pre["h"][0]["matcher"].as_str(), Some(".*"));
        assert_eq!(command(&pre["h"][0]), cmd("typing"));
        assert_eq!(pre["h"][1]["matcher"].as_str(), Some("Bash|apply_patch"));
        assert_eq!(command(&pre["h"][1]), cmd("gate"));
        let post = hook("PostToolUse");
        assert_eq!(post["h"][0]["matcher"].as_str(), Some("mcp__cortadis__.*"));
        assert_eq!(command(&post["h"][0]), cmd("taint"));
        let end = hook("SessionEnd");
        assert_eq!(command(&end["h"][0]), cmd("exit"));
        assert_eq!(
            end["h"][0]["hooks"][0]["timeout"].as_integer(),
            Some(SESSION_END_TIMEOUT as i64)
        );
        assert_eq!(args.last().unwrap(), "--search");
    }
}
