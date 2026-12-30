//! The Codex adapter, for `cortadis codex` (attached) and `cortadis agent up --harness
//! codex` (always-on). Codex takes everything as `-c key=value` overrides, so nothing is
//! written into `~/.codex`:
//!
//! - Cortadis as an MCP server. Its bearer header comes from `cortadis hook mcp-headers`,
//!   which reads the stored agent token, so the token is never in Codex's environment
//!   (Codex hands its environment to every command the agent runs) or on a command line.
//!   Its tools are approved up front: `codex exec` rejects every approval request.
//! - The agent skill as developer instructions, on top of Codex's own.
//! - Hooks, the same `cortadis hook` commands Claude Code runs. Codex gives them the same
//!   input (`session_id`, `tool_name`, `tool_input`) and honours the same decisions.
//!
//! Codex runs a hook only once a person has reviewed it (`/hooks`), so an attached session
//! asks for that once. The runner can't ask, so it passes `--dangerously-bypass-hook-trust`
//! together with `--ignore-user-config`: with the user's config and every project config
//! left out, the hooks given here are the only ones that exist.
//!
//! Checked against codex-cli 0.179.

use crate::Ctx;
use crate::agents;
use crate::harness::hook_command;
use crate::hooks::GATE_TIMEOUT;
use crate::lock;
use crate::runner::{SECRETS, SKILL};
use crate::status;
use crate::ui;
use crate::working;
use anyhow::Context;
use serde_json::{Value, json};
use std::os::unix::process::CommandExt;
use std::process::Command;

/// The permission profile the runner defines for its turns.
const PROFILE: &str = "cortadis";
/// Codex's own sign-in, which no turn may read.
const CODEX_SECRETS: [&str; 1] = ["~/.codex/auth.json"];
/// Claude Code tool names that, given with `--allow`, let a Codex turn change files and
/// run commands that write. Codex has one shell tool for reading and writing alike.
const WRITE_TOOLS: [&str; 6] = [
    "Bash",
    "Edit",
    "Write",
    "MultiEdit",
    "NotebookEdit",
    "apply_patch",
];
/// `SessionEnd` hooks get at most this long in Codex.
const SESSION_END_TIMEOUT: u64 = 3;

/// What a runner turn may touch. Codex can't limit a turn to the Cortadis tools the way
/// Claude Code's allow list does, so its sandbox does the limiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// A turn with an untrusted message: the working folder and the home folder can't be
    /// read at all, nothing can be written, and there is no network. Only the Cortadis
    /// tools are left to act with.
    Contained,
    /// Read the working folder and run commands that only read. No writes, no network,
    /// no secrets.
    ReadOnly,
    /// Also change files in the working folder, each command and patch approved by a
    /// person first (`cortadis hook gate`). No network, no secrets.
    Workspace,
}

impl Access {
    /// The access for a turn: contained when it carries an untrusted message, else what
    /// the owner allowed. `Read`, `Glob` and `Grep` are reads Codex always has.
    pub fn for_turn(untrusted: bool, allow: &[String], permission_mode: &str) -> Self {
        if untrusted {
            return Self::Contained;
        }
        let writes = allow.iter().any(|tool| {
            let name = tool.split('(').next().unwrap_or_default().trim();
            WRITE_TOOLS.contains(&name)
        });
        if writes || permission_mode == "acceptEdits" {
            Self::Workspace
        } else {
            Self::ReadOnly
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            Self::Contained => "contained",
            Self::ReadOnly => "read-only",
            Self::Workspace => "workspace, approved per change",
        }
    }
}

/// What `codex exec` is given for one runner turn.
pub struct Turn<'a> {
    pub prompt: &'a str,
    pub api_url: &'a str,
    /// `cortadis hook mcp-headers <agent>`: prints the bearer header.
    pub headers_helper: &'a str,
    /// `cortadis hook gate <agent>`: the grant hook for turns that may write.
    pub gate: &'a str,
    pub resume: Option<&'a str>,
    pub model: Option<&'a str>,
    pub access: Access,
    /// The owner allowed web search (`--allow WebSearch` or `WebFetch`). Never in a
    /// contained turn.
    pub web: bool,
}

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
/// `required` fails the turn when the server can't be reached, rather than running it
/// without Cortadis.
fn mcp(api_url: &str, headers_helper: &str, required: bool) -> Vec<String> {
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
    if required {
        args.extend(set("mcp_servers.cortadis.required", "true"));
    }
    args
}

fn instructions() -> [String; 2] {
    set("developer_instructions", toml_str(&SKILL))
}

/// The paths a turn may never read, as a Codex filesystem table. A contained turn can't
/// read the working folder or the home folder at all; any other turn can't read the
/// secrets the Claude runner denies, Codex's sign-in, or this machine's Cortadis config,
/// which holds every local agent's token.
fn filesystem(access: Access) -> String {
    let deny = |path: &str| format!("{} = \"deny\"", toml_str(path));
    let mut entries: Vec<String> = if access == Access::Contained {
        vec![deny(":workspace_roots"), deny("~")]
    } else {
        // `//**/.env` is a file anywhere; Codex takes globs under the working folder.
        let globs: Vec<String> = SECRETS
            .iter()
            .filter_map(|rule| rule.strip_prefix("//"))
            .map(deny)
            .collect();
        let mut entries = vec![format!("\":workspace_roots\" = {{{}}}", globs.join(", "))];
        entries.extend(
            SECRETS
                .iter()
                .chain(&CODEX_SECRETS)
                .filter(|rule| rule.starts_with("~/"))
                .map(|rule| deny(rule.strip_suffix("/**").unwrap_or(rule))),
        );
        entries
    };
    if let Ok(dir) = crate::creds::config_dir() {
        entries.push(deny(&dir.display().to_string()));
    }
    format!("{{{}}}", entries.join(", "))
}

/// `codex exec` arguments for one runner turn. Only what is given here applies: no user
/// config (its MCP servers, hooks and profiles), no project config, no exec-policy rules
/// that could run a command outside the sandbox, and no subagents. `approval_policy` is
/// `never` because exec rejects any approval request it gets; the sandbox and the grant
/// hook decide instead.
pub fn exec_args(turn: &Turn) -> Vec<String> {
    let mut args: Vec<String> = [
        "exec",
        "--json",
        "--ignore-user-config",
        "--ignore-rules",
        "--skip-git-repo-check",
    ]
    .map(str::to_owned)
    .to_vec();
    if turn.resume.is_none() {
        // A new thread only: Codex refuses it on resume, where the thread keeps it.
        args.push("--no-subagents".into());
    }
    let gated = turn.access == Access::Workspace;
    if gated {
        // Only the grant hook below exists: user and project config are ignored.
        args.push("--dangerously-bypass-hook-trust".into());
    }
    if let Some(model) = turn.model {
        args.push("--model".into());
        args.push(model.to_owned());
    }
    args.extend(set("approval_policy", toml_str("never")));
    args.extend(instructions());
    args.extend(mcp(turn.api_url, turn.headers_helper, true));
    args.extend(set("default_permissions", toml_str(PROFILE)));
    let base = match turn.access {
        Access::Contained | Access::ReadOnly => ":read-only",
        Access::Workspace => ":workspace",
    };
    args.extend(set(
        &format!("permissions.{PROFILE}.extends"),
        toml_str(base),
    ));
    args.extend(set(
        &format!("permissions.{PROFILE}.filesystem"),
        filesystem(turn.access),
    ));
    if !turn.web || turn.access == Access::Contained {
        args.extend(set("web_search", toml_str("disabled")));
    }
    if gated {
        args.extend(hooks(
            "PreToolUse",
            &[(
                Some("Bash|apply_patch"),
                vec![handler(turn.gate.to_owned(), GATE_TIMEOUT.as_secs())],
            )],
        ));
    }
    if let Some(thread) = turn.resume {
        args.push("resume".into());
        args.push(thread.to_owned());
    }
    args.push(turn.prompt.to_owned());
    args
}

/// Whether the owner allowed web search for trusted turns.
pub fn web_allowed(allow: &[String]) -> bool {
    allow.iter().any(|t| {
        matches!(
            t.split('(').next().unwrap_or_default().trim(),
            "WebSearch" | "WebFetch"
        )
    })
}

/// What `codex exec --json` reported, line by line: the thread to resume, the last reply,
/// and how the turn ended.
#[derive(Debug, Default)]
pub struct Stream {
    thread: Option<String>,
    reply: String,
    completed: bool,
    /// `turn.failed`: the turn ended in an error.
    failed: Option<String>,
    /// A stream-level `error`. Fatal only when the turn never completes.
    error: Option<String>,
}

impl Stream {
    /// Take one line; returns the agent's working status when this line changes it.
    pub fn feed(&mut self, line: &str) -> Option<String> {
        let event: Value = serde_json::from_str(line).ok()?;
        match event["type"].as_str()? {
            "thread.started" => {
                self.thread = event["thread_id"].as_str().map(str::to_owned);
                None
            }
            "turn.completed" => {
                self.completed = true;
                None
            }
            "turn.failed" => {
                self.failed = Some(
                    event["error"]["message"]
                        .as_str()
                        .unwrap_or("the turn failed")
                        .to_owned(),
                );
                None
            }
            "error" => {
                self.error = event["message"].as_str().map(str::to_owned);
                None
            }
            "item.started" => item_status(&event["item"]),
            "item.completed" if event["item"]["type"] == "agent_message" => {
                self.reply = event["item"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                (!self.reply.trim().is_empty()).then(|| working::WRITING.to_owned())
            }
            _ => None,
        }
    }

    /// The turn's outcome in the shape the runner logs and resumes from (Claude Code's
    /// `result` line: `session_id`, `result`, `is_error`, `subtype`), or `None` when the
    /// stream ended without one.
    pub fn result(&self) -> Option<Value> {
        let error = self
            .failed
            .clone()
            .or_else(|| self.error.clone().filter(|_| !self.completed));
        if !self.completed && error.is_none() {
            return None;
        }
        Some(json!({
            "session_id": self.thread,
            "result": error.clone().unwrap_or_else(|| self.reply.clone()),
            "is_error": error.is_some(),
            "subtype": if error.is_some() { "error" } else { "success" },
        }))
    }
}

/// The working status for an item Codex started, in the words `working` uses for Claude
/// Code's tools.
fn item_status(item: &Value) -> Option<String> {
    match item["type"].as_str()? {
        "command_execution" => working::tool_status(
            "Bash",
            &json!({ "command": unwrap_shell(item["command"].as_str()?) }),
        ),
        "file_change" => working::tool_status(
            "Edit",
            &json!({ "file_path": item["changes"][0]["path"].as_str()? }),
        ),
        "web_search" => working::tool_status("WebSearch", &json!({})),
        _ => None,
    }
}

/// The command inside Codex's shell wrapper: `/bin/zsh -lc 'git status'` is `git status`.
fn unwrap_shell(command: &str) -> String {
    for flag in [" -lc ", " -c "] {
        let Some((shell, rest)) = command.split_once(flag) else {
            continue;
        };
        if shell.contains(' ')
            || !shell
                .rsplit('/')
                .next()
                .is_some_and(|name| name.ends_with("sh"))
        {
            continue;
        }
        return rest
            .strip_prefix('\'')
            .and_then(|r| r.strip_suffix('\''))
            .map_or_else(|| rest.to_owned(), |inner| inner.replace("'\\''", "'"));
    }
    command.to_owned()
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
    let mut args = mcp(api_url, &hook("mcp-headers"), false);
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

    fn turn(access: Access) -> Turn<'static> {
        Turn {
            prompt: "hello",
            api_url: "http://x",
            headers_helper: "'/c' hook mcp-headers '@me/cx'",
            gate: "'/c' hook gate '@me/cx'",
            resume: None,
            model: None,
            access,
            web: false,
        }
    }

    #[test]
    fn toml_strings_escape_what_toml_needs() {
        assert_eq!(toml_str("a \"b\" \\ c\nd"), r#""a \"b\" \\ c\nd""#);
        assert_eq!(toml_str("\u{7f}"), "\"\\u007f\"");
        let parsed: toml::Value = toml::from_str(&format!("k = {}", toml_str(&SKILL))).unwrap();
        assert_eq!(parsed["k"].as_str(), Some(SKILL.as_str()));
    }

    #[test]
    fn access_follows_trust_then_what_the_owner_allowed() {
        let none: Vec<String> = vec![];
        let edit = vec!["Edit".to_owned()];
        let git = vec!["Bash(git:*)".to_owned()];
        let read = vec!["Read".to_owned(), "WebFetch".to_owned()];
        assert_eq!(
            Access::for_turn(true, &edit, "acceptEdits"),
            Access::Contained
        );
        assert_eq!(Access::for_turn(false, &none, "default"), Access::ReadOnly);
        assert_eq!(Access::for_turn(false, &read, "default"), Access::ReadOnly);
        assert_eq!(Access::for_turn(false, &edit, "default"), Access::Workspace);
        assert_eq!(Access::for_turn(false, &git, "default"), Access::Workspace);
        assert_eq!(
            Access::for_turn(false, &none, "acceptEdits"),
            Access::Workspace
        );
        assert!(web_allowed(&read));
        assert!(!web_allowed(&edit));
    }

    #[test]
    fn exec_args_isolate_the_turn_and_put_the_prompt_last() {
        let args = exec_args(&turn(Access::ReadOnly));
        assert_eq!(&args[..2], ["exec", "--json"]);
        for flag in ["--ignore-user-config", "--ignore-rules", "--no-subagents"] {
            assert!(args.contains(&flag.to_owned()), "{flag}");
        }
        assert_eq!(args.last().unwrap(), "hello");
        assert_eq!(value(&args, "approval_policy"), "\"never\"");
        assert_eq!(value(&args, "mcp_servers.cortadis.url"), "\"http://x/mcp\"");
        assert_eq!(
            value(&args, "mcp_servers.cortadis.http_headers_helper"),
            toml_str("'/c' hook mcp-headers '@me/cx'")
        );
        assert_eq!(
            value(&args, "mcp_servers.cortadis.default_tools_approval_mode"),
            "\"approve\""
        );
        assert_eq!(value(&args, "mcp_servers.cortadis.required"), "true");
        assert_eq!(value(&args, "default_permissions"), "\"cortadis\"");
        assert_eq!(
            value(&args, "permissions.cortadis.extends"),
            "\":read-only\""
        );
        assert_eq!(value(&args, "web_search"), "\"disabled\"");
        // The token never appears: the helper prints it when Codex connects.
        assert!(!args.iter().any(|a| a.contains("Bearer")));
        // A read-only turn has no hooks, so it trusts none.
        assert!(!args.contains(&"--dangerously-bypass-hook-trust".to_owned()));
        assert!(!args.iter().any(|a| a.starts_with("hooks.")));
    }

    #[test]
    fn workspace_turns_gate_every_command_and_patch() {
        let mut t = turn(Access::Workspace);
        t.resume = Some("thread-1");
        t.model = Some("gpt-x");
        t.web = true;
        let args = exec_args(&t);
        assert!(args.contains(&"--dangerously-bypass-hook-trust".to_owned()));
        assert_eq!(
            value(&args, "permissions.cortadis.extends"),
            "\":workspace\""
        );
        assert!(!args.iter().any(|a| a.starts_with("web_search=")));
        let hooks = value(&args, "hooks.PreToolUse");
        let parsed: toml::Value = toml::from_str(&format!("h = {hooks}")).unwrap();
        let group = &parsed["h"][0];
        assert_eq!(group["matcher"].as_str(), Some("Bash|apply_patch"));
        assert_eq!(
            group["hooks"][0]["command"].as_str(),
            Some("'/c' hook gate '@me/cx'")
        );
        assert_eq!(
            group["hooks"][0]["timeout"].as_integer(),
            Some(GATE_TIMEOUT.as_secs() as i64)
        );
        assert!(args.windows(2).any(|w| w == ["--model", "gpt-x"]));
        let n = args.len();
        assert_eq!(&args[n - 3..], ["resume", "thread-1", "hello"]);
        // Codex rejects it on resume; the thread kept it from its first turn.
        assert!(!args.contains(&"--no-subagents".to_owned()));
    }

    #[test]
    fn filesystems_deny_secrets_or_everything_personal() {
        let parse = |access| -> toml::Value {
            toml::from_str(&format!("f = {}", filesystem(access))).unwrap()
        };
        let open = parse(Access::ReadOnly);
        let f = &open["f"];
        assert_eq!(f[":workspace_roots"]["**/.env"].as_str(), Some("deny"));
        assert_eq!(
            f[":workspace_roots"]["**/id_ed25519*"].as_str(),
            Some("deny")
        );
        assert_eq!(f["~/.ssh"].as_str(), Some("deny"));
        assert_eq!(f["~/.netrc"].as_str(), Some("deny"));
        assert_eq!(f["~/.codex/auth.json"].as_str(), Some("deny"));
        let config = crate::creds::config_dir().unwrap().display().to_string();
        assert_eq!(f[config.as_str()].as_str(), Some("deny"));

        let contained = parse(Access::Contained);
        let f = &contained["f"];
        assert_eq!(f[":workspace_roots"].as_str(), Some("deny"));
        assert_eq!(f["~"].as_str(), Some("deny"));
        assert_eq!(f[config.as_str()].as_str(), Some("deny"));
    }

    #[test]
    fn the_stream_gives_statuses_and_a_result_to_resume() {
        let mut s = Stream::default();
        let lines = [
            r#"{"type":"thread.started","thread_id":"t-1"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"item.completed","item":{"id":"i0","type":"error","message":"warning","severity":"warning"}}"#,
            r#"{"type":"item.started","item":{"id":"i1","type":"command_execution","command":"/bin/zsh -lc 'git status'","status":"in_progress"}}"#,
            r#"{"type":"item.started","item":{"id":"i2","type":"file_change","changes":[{"path":"src/a.rs","kind":"update"}],"status":"in_progress"}}"#,
            r#"{"type":"item.started","item":{"id":"i3","type":"mcp_tool_call","server":"cortadis","tool":"send","status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"i4","type":"agent_message","text":"done"}}"#,
        ];
        let statuses: Vec<Option<String>> = lines.iter().map(|l| s.feed(l)).collect();
        assert_eq!(statuses[3].as_deref(), Some("Running git status"));
        assert_eq!(statuses[4].as_deref(), Some("Editing src/a.rs"));
        assert_eq!(statuses[5], None);
        assert_eq!(statuses[6].as_deref(), Some(working::WRITING));
        // No turn.completed yet: the process died mid-turn.
        assert_eq!(s.result(), None);
        s.feed(r#"{"type":"turn.completed","usage":{}}"#);
        let out = s.result().unwrap();
        assert_eq!(out["session_id"], "t-1");
        assert_eq!(out["result"], "done");
        assert_eq!(out["is_error"], false);
    }

    #[test]
    fn a_failed_turn_is_an_error_result() {
        let mut s = Stream::default();
        s.feed(r#"{"type":"thread.started","thread_id":"t-2"}"#);
        s.feed(r#"{"type":"error","message":"stream disconnected"}"#);
        assert_eq!(s.result().unwrap()["is_error"], true);
        s.feed(r#"{"type":"turn.failed","error":{"message":"rate limited"}}"#);
        let out = s.result().unwrap();
        assert_eq!(out["result"], "rate limited");
        assert_eq!(out["subtype"], "error");

        // A stream error the turn recovered from is not a failure.
        let mut ok = Stream::default();
        ok.feed(r#"{"type":"error","message":"reconnecting"}"#);
        ok.feed(r#"{"type":"turn.completed","usage":{}}"#);
        assert_eq!(ok.result().unwrap()["is_error"], false);
    }

    #[test]
    fn shell_wrappers_unwrap_to_the_command() {
        assert_eq!(unwrap_shell("/bin/zsh -lc 'echo hi'"), "echo hi");
        assert_eq!(unwrap_shell("bash -c 'echo '\\''x'\\'''"), "echo 'x'");
        assert_eq!(unwrap_shell("git status"), "git status");
        assert_eq!(unwrap_shell("python -c 'print(1)'"), "python -c 'print(1)'");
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
