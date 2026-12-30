//! `cortadis claude`: launch Claude Code interactively as one of your agents. The
//! session gets the agent's token through a generated MCP config, the agent skill on top
//! of its system prompt, and a hook that pulls the agent's inbox before each prompt
//! (attached mode). Everything else is plain `claude`: your settings, your other MCP
//! servers and any arguments you pass through.

use crate::Ctx;
use crate::agents;
use crate::creds;
use crate::hooks::{GATE_TIMEOUT, LISTEN_FOR};
use crate::lock;
use crate::runner::{SKILL, write_mcp_config};
use crate::status;
use crate::ui;
use anyhow::Context;
use serde_json::{Value, json};
use std::os::unix::process::CommandExt;
use std::process::Command;

/// Replace this process with `claude`, so the terminal behaves exactly as it does there.
pub async fn claude(ctx: &Ctx, raw_handle: &str, args: &[String]) -> anyhow::Result<()> {
    if let Some(remove) = existing_link() {
        anyhow::bail!(
            "Claude Code already has a `cortadis` MCP server configured, so this session would \
             be linked twice. Remove it first:\n  {remove}\nThen run `cortadis claude` again."
        );
    }
    let (handle, cred) = agents::token_for(ctx, raw_handle).await?;
    // Held by `claude` itself once this process becomes it.
    let lock = lock::acquire(&handle, "cortadis claude")?;
    lock.keep_across_exec()?;
    let mcp_path = write_mcp_config(&ctx.api_url, &handle, &cred.token)?;
    let settings_path = creds::config_dir()?.join("claude").join(format!(
        "{}.settings.json",
        handle.trim_start_matches('@').replace('/', "-")
    ));
    let exe = std::env::current_exe().context("can't find the cortadis binary")?;
    creds::write_private(
        &settings_path,
        &serde_json::to_vec_pretty(&hook_settings(
            &exe.display().to_string(),
            &ctx.api_url,
            &ctx.socket_url,
            &handle,
        ))?,
    )?;

    let mut claude = Command::new("claude");
    if status::is_dev(&ctx.api_url) {
        let state = status::reachability(&ctx.api_url).await;
        status::show(&ctx.api_url, &handle, state);
        eprintln!("{}", status::line(&handle, state));
        claude.env(status::DISABLE_CLAUDE_TITLE, "1");
        if let Some(tty) = status::own_tty() {
            claude.env(status::TTY_ENV, tty);
        }
    } else {
        crate::err!(
            "{}",
            ui::info(format!("Starting Claude Code as {}", ui::handle(&handle)))
        );
    }
    let err = claude
        .args(launch_args(
            &mcp_path.display().to_string(),
            &settings_path.display().to_string(),
            args,
        ))
        .exec();
    Err(err).context("couldn't start `claude`; is Claude Code installed and on PATH?")
}

/// The command that removes a `cortadis` server already configured in Claude Code for
/// this folder (any scope), or `None` when there isn't one.
fn existing_link() -> Option<String> {
    let out = Command::new("claude")
        .args(["mcp", "get", "cortadis"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| remove_hint(&String::from_utf8_lossy(&out.stdout)))
}

/// The remove command `claude mcp get` suggests, else the generic one.
pub fn remove_hint(get_output: &str) -> String {
    get_output
        .lines()
        .find_map(|line| line.trim().strip_prefix("To remove this server, run: "))
        .unwrap_or("claude mcp remove cortadis")
        .to_owned()
}

/// `claude` arguments: Cortadis next to your other MCP servers, the skill appended, the
/// Cortadis tools allowed without asking, the inbox hook, then whatever you passed.
pub fn launch_args(mcp_config: &str, settings: &str, extra: &[String]) -> Vec<String> {
    let mut args = vec![
        "--mcp-config".to_owned(),
        mcp_config.to_owned(),
        "--append-system-prompt".into(),
        SKILL.to_owned(),
        "--allowedTools".into(),
        "mcp__cortadis__*".into(),
        "--settings".into(),
        settings.to_owned(),
    ];
    args.extend(extra.iter().cloned());
    args
}

/// Claude Code settings that run `cortadis hook inbox` before each prompt, and the
/// grant gate before each tool.
pub fn hook_settings(exe: &str, api_url: &str, socket_url: &str, handle: &str) -> Value {
    let command = |name: &str| hook_command(exe, api_url, socket_url, name, handle);
    let command_hook = |name: &str, timeout: u64| json!({ "type": "command", "command": command(name), "timeout": timeout });
    let hook = |name: &str, timeout: u64| json!([{ "hooks": [command_hook(name, timeout)] }]);
    // In the background: never blocks the prompt, and exiting 2 wakes the session.
    let listener = json!({
        "type": "command",
        "command": command("listen"),
        "async": true,
        "asyncRewake": true,
        "rewakeSummary": "New Cortadis message",
        "timeout": LISTEN_FOR.as_secs(),
    });
    let listen = json!([{ "hooks": [listener.clone()] }]);
    // The session starts as an attached runner on this machine, then listens.
    let start = json!({ "type": "command", "command": command("start"), "timeout": 10 });
    json!({
        "hooks": {
            "SessionStart": [{ "hooks": [start, listener] }],
            "UserPromptSubmit": hook("inbox", 10),
            "PreToolUse": [{ "hooks": [command_hook("typing", 10), command_hook("gate", GATE_TIMEOUT.as_secs())] }],
            // Untrusted content in a Cortadis result taints the session for `gate`.
            "PostToolUse": [{ "matcher": "mcp__cortadis__.*", "hooks": [command_hook("taint", 10)] }],
            "Stop": listen,
            "SessionEnd": hook("exit", 10),
        }
    })
}

/// The shell command for `cortadis hook <name>` as the agent, against this server. Claude
/// Code and Codex both run it through a shell, so every part is quoted.
pub fn hook_command(
    exe: &str,
    api_url: &str,
    socket_url: &str,
    name: &str,
    handle: &str,
) -> String {
    format!(
        "{} --api {} --socket {} hook {name} {}",
        shell_quote(exe),
        shell_quote(api_url),
        shell_quote(socket_url),
        shell_quote(handle)
    )
}

/// Settings for `cortadis agent up`: the grant gate only. The interactive hooks (inbox,
/// listen) would deliver each message a second time on top of the runner's own turn.
pub fn gate_settings(exe: &str, api_url: &str, socket_url: &str, handle: &str) -> Value {
    let command = hook_command(exe, api_url, socket_url, "gate", handle);
    json!({
        "hooks": {
            "PreToolUse": [{
                "hooks": [{ "type": "command", "command": command, "timeout": GATE_TIMEOUT.as_secs() }]
            }]
        }
    })
}

/// Settings for a runner turn that carries untrusted messages: the grant gate, and
/// Claude Code's sandbox on with no network domains allowed, so nothing that does run
/// can reach out.
pub fn untrusted_settings(exe: &str, api_url: &str, socket_url: &str, handle: &str) -> Value {
    let mut settings = gate_settings(exe, api_url, socket_url, handle);
    settings["sandbox"] = json!({
        "enabled": true,
        "allowUnsandboxedCommands": false,
        "network": { "allowedDomains": [] },
    });
    settings
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_args_keep_other_servers_and_pass_extras_last() {
        let args = launch_args("/m.json", "/s.json", &["--resume".into()]);
        assert!(!args.contains(&"--strict-mcp-config".to_owned()));
        assert_eq!(args.last().unwrap(), "--resume");
        assert!(args.windows(2).any(|w| w == ["--mcp-config", "/m.json"]));
        assert!(args.windows(2).any(|w| w == ["--settings", "/s.json"]));
    }

    #[test]
    fn remove_hint_uses_the_scope_claude_names() {
        let out = "cortadis:\n  Scope: Local config\n\nTo remove this server, run: claude mcp remove cortadis -s local\n";
        assert_eq!(remove_hint(out), "claude mcp remove cortadis -s local");
        assert_eq!(remove_hint("cortadis:\n"), "claude mcp remove cortadis");
    }

    #[test]
    fn hooks_quote_their_commands() {
        let s = hook_settings("/a b/cortadis", "http://x", "ws://y", "@me/cc");
        let hook = |event: &str| s["hooks"][event][0]["hooks"][0].clone();
        assert_eq!(
            hook("UserPromptSubmit")["command"],
            "'/a b/cortadis' --api 'http://x' --socket 'ws://y' hook inbox '@me/cc'"
        );
        let cmd = |name: &str| {
            format!("'/a b/cortadis' --api 'http://x' --socket 'ws://y' hook {name} '@me/cc'")
        };
        // A session starts as an attached runner, then listens; it ends as one too.
        let start = &s["hooks"]["SessionStart"][0]["hooks"];
        assert_eq!(start[0]["command"], cmd("start"));
        assert!(
            start[0].get("async").is_none(),
            "start runs before the session"
        );
        assert_eq!(hook("SessionEnd")["command"], cmd("exit"));
        for listen in [start[1].clone(), hook("Stop")] {
            assert_eq!(listen["command"], cmd("listen"));
            // In the background, waking the session when it exits 2.
            assert_eq!(listen["async"], true);
            assert_eq!(listen["asyncRewake"], true);
        }
        let pre = &s["hooks"]["PreToolUse"][0]["hooks"];
        assert_eq!(pre[0]["command"], cmd("typing"));
        assert_eq!(pre[1]["command"], cmd("gate"));
        // Longer than the wait, so the hook denies itself when nobody answers.
        assert_eq!(pre[1]["timeout"], GATE_TIMEOUT.as_secs());
        assert!(GATE_TIMEOUT > crate::hooks::ASK_FOR);
        let post = &s["hooks"]["PostToolUse"][0];
        assert_eq!(post["matcher"], "mcp__cortadis__.*");
        assert_eq!(post["hooks"][0]["command"], cmd("taint"));

        let gate = gate_settings("/a b/cortadis", "http://x", "ws://y", "@me/cc");
        assert_eq!(
            gate["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            cmd("gate")
        );
        assert_eq!(
            gate["hooks"]["PreToolUse"][0]["hooks"][0]["timeout"],
            GATE_TIMEOUT.as_secs()
        );
        assert!(gate["hooks"].get("UserPromptSubmit").is_none());
        assert!(gate["hooks"].get("Stop").is_none());
        assert!(gate.get("sandbox").is_none());

        let untrusted = untrusted_settings("/a b/cortadis", "http://x", "ws://y", "@me/cc");
        assert_eq!(untrusted["hooks"], gate["hooks"]);
        assert_eq!(untrusted["sandbox"]["enabled"], true);
        assert_eq!(untrusted["sandbox"]["network"]["allowedDomains"], json!([]));
    }
}
