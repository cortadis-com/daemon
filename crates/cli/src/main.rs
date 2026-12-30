//! `cortadis`: sign in, talk in rooms, run tasks and keep agents always on.

// The CLI is Unix only: the daemon's local API is a Unix socket (the protocol crate's
// `client` is `#[cfg(unix)]` too), and credentials, locks, menus and harness launches
// use Unix permissions, file descriptors, termios and `exec`. Elsewhere the crate
// compiles to a stub, so workspace builds and the Windows CI check still pass.
#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!(
        "{}: not supported on this platform yet",
        cortadis_daemon_protocol::FLAVOR.cli_bin
    );
    std::process::ExitCode::FAILURE
}

#[cfg(unix)]
mod agents;
#[cfg(unix)]
mod api;
#[cfg(unix)]
mod auth;
#[cfg(unix)]
mod chat;
#[cfg(unix)]
mod codex;
#[cfg(unix)]
mod creds;
#[cfg(unix)]
mod daemon;
#[cfg(unix)]
mod dash;
#[cfg(unix)]
mod doctor;
#[cfg(unix)]
mod harness;
#[cfg(unix)]
mod hooks;
#[cfg(unix)]
mod lock;
#[cfg(unix)]
mod machine;
#[cfg(unix)]
mod menu;
#[cfg(unix)]
mod rooms;
#[cfg(unix)]
mod runner;
#[cfg(unix)]
mod setup;
#[cfg(unix)]
mod socket;
#[cfg(unix)]
mod status;
#[cfg(unix)]
mod tasks;
#[cfg(unix)]
mod tool;
#[cfg(unix)]
mod tui;
#[cfg(unix)]
mod ui;
#[cfg(unix)]
mod wake;
#[cfg(unix)]
mod working;

#[cfg(unix)]
use anyhow::Context;
#[cfg(unix)]
use api::Api;
#[cfg(unix)]
use clap::{Parser, Subcommand};
#[cfg(unix)]
use creds::Credentials;
#[cfg(unix)]
use serde_json::Value;
#[cfg(unix)]
use std::path::PathBuf;

#[cfg(unix)]
use cortadis_daemon_protocol::FLAVOR;

#[cfg(unix)]
/// The production build: `cortadis`, cortadis.com only.
#[cfg(not(feature = "dev"))]
const ABOUT: &str = "Rooms for people and their agents";
#[cfg(unix)]
/// The development build: `cortadis-dev`, cortadis.dev.
#[cfg(feature = "dev")]
const ABOUT: &str = "Rooms for people and their agents (development build: cortadis.dev)";

#[cfg(unix)]
#[derive(Parser)]
#[command(
    styles = ui::help_styles(),
    name = FLAVOR.cli_bin,
    bin_name = FLAVOR.cli_bin,
    version,
    about = ABOUT
)]
struct Cli {
    /// On `agent create|update`, `run` and `exec`: KEY=VALUE sets an environment variable
    /// for the agent (repeatable). Elsewhere it picks the server; this build only has prod.
    #[cfg(not(feature = "dev"))]
    #[arg(long, global = true, value_name = "KEY=VALUE", value_parser = parse_env_arg, action = clap::ArgAction::Append)]
    env: Vec<EnvArg>,
    /// Which Cortadis to talk to: cortadis.dev (default) or an API on this machine.
    /// On `agent create|update`, `run` and `exec`, KEY=VALUE instead sets an environment
    /// variable for the agent (repeatable). Default: CORTADIS_ENV, else dev.
    #[cfg(feature = "dev")]
    #[arg(long, global = true, value_name = "dev|local|KEY=VALUE", value_parser = parse_env_arg, action = clap::ArgAction::Append)]
    env: Vec<EnvArg>,
    /// The API base URL, instead of the one `--env` picks.
    #[cfg(feature = "dev")]
    #[arg(long, global = true, env = "CORTADIS_API")]
    api: Option<String>,
    /// The WebSocket URL, instead of the one `--env` picks.
    #[cfg(feature = "dev")]
    #[arg(long, global = true, env = "CORTADIS_SOCKET")]
    socket: Option<String>,
    /// Production builds take `--api`/`--socket` only with the production URLs, for
    /// harness hooks older versions wrote (`cortadis --api ... --socket ... hook ...`).
    #[cfg(not(feature = "dev"))]
    #[arg(long, global = true, hide = true)]
    api: Option<String>,
    #[cfg(not(feature = "dev"))]
    #[arg(long, global = true, hide = true)]
    socket: Option<String>,
    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,
    #[cfg_attr(
        not(feature = "dev"),
        doc = "The local daemon's socket (default: daemon.sock in ~/.config/cortadis)."
    )]
    #[cfg_attr(
        feature = "dev",
        doc = "The local daemon's socket (default: daemon.sock in ~/.config/cortadis-dev, cortadisd-dev's)."
    )]
    #[arg(
        long,
        global = true,
        env = "CORTADIS_DAEMON_SOCKET",
        value_name = "PATH"
    )]
    daemon_socket: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[cfg(unix)]
/// `--env` is the server everywhere, and an agent's environment variable on the daemon
/// commands that take one (the agent spec's `env` field shares the flag name).
#[derive(Clone, Debug, PartialEq, Eq)]
enum EnvArg {
    Server(Server),
    Var(String),
}

#[cfg(unix)]
fn parse_env_arg(s: &str) -> Result<EnvArg, String> {
    use clap::ValueEnum;
    if s.contains('=') {
        cortadis_daemon_protocol::agent::parse_env_pair(s)?;
        return Ok(EnvArg::Var(s.to_owned()));
    }
    Server::from_str(s, true).map(EnvArg::Server).map_err(|_| {
        format!(
            "expected {} (or KEY=VALUE on agent create/update, run and exec), got {s:?}",
            Server::CHOICES
        )
    })
}

#[cfg(unix)]
/// The server `--env` picks: the last one given, else CORTADIS_ENV, else this build's.
fn server_of(env: &[EnvArg]) -> anyhow::Result<Server> {
    use clap::ValueEnum;
    if let Some(s) = env.iter().rev().find_map(|e| match e {
        EnvArg::Server(s) => Some(*s),
        EnvArg::Var(_) => None,
    }) {
        return Ok(s);
    }
    match std::env::var("CORTADIS_ENV") {
        Ok(v) if !v.is_empty() => Server::from_str(&v, true)
            .map_err(|_| anyhow::anyhow!("CORTADIS_ENV={v:?}: expected {}", Server::CHOICES)),
        _ => Ok(Server::DEFAULT),
    }
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum ThemeArg {
    Light,
    Dark,
}

#[cfg(unix)]
/// The servers this build can talk to. A production build has cortadis.com only; the
/// development build has cortadis.dev and an API on this machine, and never production.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Server {
    /// cortadis.com
    #[cfg(not(feature = "dev"))]
    Prod,
    /// cortadis.dev, the development environment.
    #[cfg(feature = "dev")]
    #[value(alias = "staging")]
    Dev,
    /// An API on this machine (localhost:8090).
    #[cfg(feature = "dev")]
    Local,
}

#[cfg(unix)]
impl Server {
    #[cfg(not(feature = "dev"))]
    const DEFAULT: Self = Self::Prod;
    #[cfg(feature = "dev")]
    const DEFAULT: Self = Self::Dev;
    #[cfg(not(feature = "dev"))]
    pub const CHOICES: &str = "prod";
    #[cfg(feature = "dev")]
    pub const CHOICES: &str = "dev or local";

    fn api(self) -> &'static str {
        match self {
            #[cfg(not(feature = "dev"))]
            Self::Prod => FLAVOR.api_url,
            #[cfg(feature = "dev")]
            Self::Dev => FLAVOR.api_url,
            #[cfg(feature = "dev")]
            Self::Local => "http://localhost:8090",
        }
    }

    fn socket(self) -> &'static str {
        match self {
            #[cfg(not(feature = "dev"))]
            Self::Prod => FLAVOR.socket_url,
            #[cfg(feature = "dev")]
            Self::Dev => FLAVOR.socket_url,
            #[cfg(feature = "dev")]
            Self::Local => "ws://localhost:8091/v1/socket",
        }
    }
}

#[cfg(unix)]
/// The API and socket URLs. Explicit ones win. With an explicit API and no socket,
/// the socket follows that API's server (any local API gets the local socket), so
/// `CORTADIS_API=http://localhost:8090` alone works.
#[cfg(feature = "dev")]
fn endpoints(
    env: Server,
    api: Option<String>,
    socket: Option<String>,
) -> anyhow::Result<(String, String)> {
    let api = api.map_or_else(
        || env.api().to_owned(),
        |a| a.trim_end_matches('/').to_owned(),
    );
    let socket = socket.unwrap_or_else(|| {
        let server = [Server::Dev]
            .into_iter()
            .find(|s| s.api() == api)
            .unwrap_or(if status::is_dev(&api) {
                Server::Local
            } else {
                env
            });
        server.socket().to_owned()
    });
    Ok((api, socket))
}

#[cfg(unix)]
/// Production: always cortadis.com. `--api`/`--socket` are hidden and only accepted with
/// the production URLs themselves (hooks older versions wrote pass them); anything else
/// is refused rather than sending production credentials elsewhere. A `--socket` that
/// isn't a URL is the daemon's socket path (`CORTADIS_SOCKET`), not ours, and is ignored.
#[cfg(not(feature = "dev"))]
fn endpoints(
    env: Server,
    api: Option<String>,
    socket: Option<String>,
) -> anyhow::Result<(String, String)> {
    let (want_api, want_socket) = (env.api(), env.socket());
    if let Some(a) = api.filter(|a| !a.is_empty())
        && a.trim_end_matches('/') != want_api
    {
        anyhow::bail!("this build only talks to {want_api}, not {a}");
    }
    if let Some(s) = socket.filter(|s| s.contains("://"))
        && s != want_socket
    {
        anyhow::bail!("this build only talks to {want_socket}, not {s}");
    }
    Ok((want_api.to_owned(), want_socket.to_owned()))
}

#[cfg(unix)]
#[derive(Subcommand)]
enum Command {
    #[cfg_attr(not(feature = "dev"), doc = "Sign in with a device code.")]
    #[cfg_attr(
        feature = "dev",
        doc = "Sign in with a device code, or `--dev <handle>` against a local API."
    )]
    Login {
        #[cfg(feature = "dev")]
        #[arg(long, value_name = "HANDLE")]
        dev: Option<String>,
    },
    /// Sign out and forget the session token. Agent tokens are kept.
    Logout,
    /// Install the Cortadis skills for the coding agents on this machine (Claude Code, Codex, Gemini CLI, Cursor, Copilot CLI, OpenCode).
    Setup {
        /// Only these tools (default: whichever are installed).
        #[arg(long = "tool", value_enum)]
        tools: Vec<setup::Tool>,
        /// Write without asking.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Keep one copy in ~/.cortadis/skills and symlink each tool's skills to it.
        #[arg(long)]
        link: bool,
    },
    /// Check this machine's setup and say how to fix what's off. Exits 1 on a failure.
    Doctor,
    /// Show who you are signed in as.
    Whoami,
    /// List your rooms, or create one and add members.
    Rooms {
        #[command(subcommand)]
        command: Option<RoomsCommand>,
    },
    /// Send a text message to a room.
    Send { room: String, text: String },
    /// Print a room's latest messages.
    Read {
        room: String,
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: i64,
    },
    /// Line-mode chat: history, then live messages; each stdin line is sent.
    Chat { room: String },
    /// Create, list and run agents.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    /// Connect a harness to Cortadis over MCP.
    Mcp {
        #[command(subcommand)]
        command: McpCommand,
    },
    /// Run, list and attach to tasks.
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },
    /// Approve a pending step, by task ID or by the approval's message ID, or a daemon
    /// decision (dec-...).
    #[command(after_help = "Examples:\n  cortadis approve t_42\n  cortadis approve dec-3")]
    Approve { id: String },
    /// Launch Claude Code as one of your agents; other arguments go to `claude`.
    Claude {
        /// The agent to be.
        #[arg(long = "as", value_name = "HANDLE", default_value = "@me/cc")]
        agent: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Launch Codex as one of your agents; other arguments go to `codex`.
    Codex {
        /// The agent to be.
        #[arg(long = "as", value_name = "HANDLE", default_value = "@me/codex")]
        agent: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// The daemon's terminal dashboard: agents, harnesses, live sessions, decisions and a shell in each agent's sandbox.
    Ui {
        /// Fake data, nothing sent anywhere: the design playground (#372).
        #[arg(long, hide = true)]
        demo: bool,
        /// Light or dark; detected from the terminal when left out.
        #[arg(long, value_enum)]
        theme: Option<ThemeArg>,
        /// Skip the logo animation (also skipped with NO_COLOR or CORTADIS_NO_ANIMATION=1).
        #[arg(long)]
        no_intro: bool,
    },
    #[command(flatten)]
    Local(daemon::LocalCommand),
    /// Hooks the harness wrapper installs.
    #[command(hide = true)]
    Hook {
        #[command(subcommand)]
        command: HookCommand,
    },
}

#[cfg(unix)]
#[derive(Subcommand)]
enum HookCommand {
    /// Print an agent's new messages for Claude Code's or Codex's `UserPromptSubmit` hook.
    Inbox {
        handle: String,
        /// Print them as Codex's `additionalContext` JSON rather than plain text.
        #[arg(long)]
        codex: bool,
    },
    /// Claude Code's `SessionStart` and `Stop` hooks, in the background: wake the
    /// session when a message for the agent arrives.
    Listen { handle: String },
    /// Claude Code's and Codex's `PreToolUse` hook: show the agent typing in rooms it
    /// works on.
    Typing { handle: String },
    /// Claude Code's and Codex's `PreToolUse` hook: spend a one-time grant before a
    /// command or a change to a file.
    Gate { handle: String },
    /// Claude Code's and Codex's `PostToolUse` hook on Cortadis tools: untrusted content
    /// in a result taints the session.
    Taint { handle: String },
    /// Claude Code's and Codex's `SessionStart` hook: the session is an attached runner on
    /// this machine.
    Start { handle: String },
    /// Claude Code's and Codex's `SessionEnd` hook: the attached runner is over.
    Exit { handle: String },
    /// Codex's MCP header helper: print the agent's bearer header as JSON.
    McpHeaders { handle: String },
    /// Claude Code's `SessionStart` hook (the Cortadis plugin): give the session its own
    /// agent and print it into context.
    Identity,
}

#[cfg(unix)]
#[derive(Subcommand)]
enum RoomsCommand {
    /// Create a room.
    Create {
        name: String,
        #[arg(long)]
        topic: Option<String>,
    },
    /// Add a person or agent to a room.
    Add {
        room: String,
        handle: String,
        #[arg(long)]
        role: Option<String>,
    },
}

#[cfg(unix)]
#[derive(Subcommand)]
enum AgentCommand {
    #[command(flatten)]
    Local(daemon::AgentLocal),
    /// Mint a token for an agent, store it and print it once.
    Token { handle: String },
    /// Pause an agent: nothing wakes it until the time is up or you resume it. Messages
    /// wait for it.
    Pause {
        handle: String,
        /// How long, like 30m, 2h or 1d. Leave out to pause until `agent resume`.
        #[arg(long = "for", value_name = "LENGTH")]
        length: Option<String>,
    },
    /// Resume a paused agent; it catches up on mentions it missed.
    Resume { handle: String },
    /// Trust an agent's current session again after it read untrusted content, without
    /// a new claim. What it already wrote stays untrusted.
    Untaint { handle: String },
    /// Run an agent always-on: answer its rooms with a headless harness.
    Up {
        handle: String,
        #[arg(long, value_enum, default_value_t = runner::Harness::Claude)]
        harness: runner::Harness,
        /// More tools the harness may use without asking, like `Edit` or `Bash(git:*)`.
        /// `Read`, `Glob` and `Grep` are always allowed. Codex has one shell tool, so any
        /// of Bash, Edit or Write lets it change files in the working folder, with every
        /// command and patch approved by a person first.
        #[arg(long = "allow", value_name = "TOOL")]
        allow: Vec<String>,
        /// The harness permission mode.
        #[arg(long, default_value = "default")]
        permission_mode: String,
    },
}

#[cfg(unix)]
#[derive(Subcommand)]
enum McpCommand {
    /// Call a Cortadis MCP tool and print its JSON result, for scripts. Acts as the agent
    /// in CORTADIS_AGENT_ID and CORTADIS_AGENT_TOKEN unless the arguments name one.
    Call {
        /// The tool (`read`, `search`, `send`...); `cortadis mcp tools` lists them.
        tool: String,
        /// Its arguments as a JSON object, e.g. '{"room": "#eng", "limit": 20}'.
        args: Option<String>,
    },
    /// List the Cortadis MCP tools; `--json` includes their input schemas.
    Tools,
    /// Fallback: link a plain `claude` to Cortadis as this agent. Prefer `cortadis claude`.
    Add {
        handle: String,
        /// Print the `claude mcp add` command instead of running it.
        #[arg(long)]
        print: bool,
        /// Link every Claude Code session, not just this folder.
        #[arg(long)]
        user: bool,
    },
}

#[cfg(unix)]
#[derive(Subcommand)]
enum TaskCommand {
    /// Give an agent a task.
    Run {
        agent: String,
        prompt: String,
        #[arg(long)]
        room: Option<String>,
    },
    /// List tasks.
    Ls,
    /// Print a task, stream its room live and interject with stdin lines.
    Attach { id: String },
}

#[cfg(unix)]
/// What every command needs: where the API is, how to print and where credentials live.
pub struct Ctx {
    pub api_url: String,
    pub socket_url: String,
    pub json: bool,
    pub creds_path: PathBuf,
    /// `--daemon-socket`: the local daemon's socket, when not the default.
    pub daemon_socket: Option<PathBuf>,
    /// `--env KEY=VALUE` values, for the agent spec and `exec`.
    pub env_vars: Vec<String>,
}

#[cfg(unix)]
impl Ctx {
    pub fn creds(&self) -> anyhow::Result<Credentials> {
        Credentials::load(&self.creds_path)
    }

    pub fn save(&self, creds: &Credentials) -> anyhow::Result<()> {
        creds.save(&self.creds_path)
    }

    /// A client acting as the signed-in person.
    pub fn person(&self) -> anyhow::Result<Api> {
        let token = self
            .creds()?
            .token
            .context("not signed in; run `cortadis login`")?;
        Ok(Api::new(&self.api_url, Some(token)))
    }

    pub fn person_token(&self) -> anyhow::Result<String> {
        self.creds()?
            .token
            .context("not signed in; run `cortadis login`")
    }

    /// Print `value` as JSON with `--json`, else run the human printer.
    pub fn output(&self, value: &Value, human: impl FnOnce()) -> anyhow::Result<()> {
        if self.json {
            println!("{}", serde_json::to_string_pretty(value)?);
        } else {
            human();
        }
        Ok(())
    }
}

#[cfg(unix)]
#[tokio::main]
async fn main() {
    // `--features dev` builds every bin target, so it also writes a `cortadis` file with
    // the development build inside. Refuse to run it under the production name.
    #[cfg(feature = "dev")]
    if env!("CARGO_BIN_NAME") != FLAVOR.cli_bin {
        eprintln!(
            "this is a development build; run `{}` instead",
            FLAVOR.cli_bin
        );
        std::process::exit(2);
    }
    // One styled line instead of the default `Error: ...` debug print. The cause chain
    // is kept, joined, so nothing is lost when it's piped.
    if let Err(e) = run().await {
        // Daemon commands fail with a code word, a next step and their own exit code.
        if let Some(f) = e.downcast_ref::<daemon::fail::Failure>() {
            if f.silent {
                std::process::exit(f.exit);
            }
            if JSON.load(std::sync::atomic::Ordering::Relaxed) {
                err!("{}", serde_json::json!({ "error": f }));
            } else {
                err!("{}", ui::error(&f.message));
                if let Some(hint) = &f.hint {
                    err!("  {} {hint}", ui::muted("next:"));
                }
            }
            std::process::exit(f.exit);
        }
        err!("{}", ui::error(format!("{e:#}")));
        std::process::exit(1);
    }
}

#[cfg(unix)]
/// `--json`, for printing errors in `main`.
static JSON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    JSON.store(cli.json, std::sync::atomic::Ordering::Relaxed);
    let env_vars: Vec<String> = cli
        .env
        .iter()
        .filter_map(|e| match e {
            EnvArg::Var(v) => Some(v.clone()),
            EnvArg::Server(_) => None,
        })
        .collect();
    let takes_vars = matches!(
        &cli.command,
        Command::Local(daemon::LocalCommand::Run { .. } | daemon::LocalCommand::Exec { .. })
            | Command::Agent {
                command: AgentCommand::Local(
                    daemon::AgentLocal::Create { .. } | daemon::AgentLocal::Update { .. }
                )
            }
    );
    if !env_vars.is_empty() && !takes_vars {
        return Err(daemon::fail::Failure::usage(format!(
            "--env {} sets an agent's environment; only `agent create`, `agent update`, `run` and `exec` take KEY=VALUE",
            env_vars[0]
        ))
        .hint(format!("pick a server with --env {}", Server::CHOICES))
        .into());
    }
    let (api_url, socket_url) = endpoints(server_of(&cli.env)?, cli.api, cli.socket)?;
    let ctx = Ctx {
        creds_path: creds::path_for(&api_url)?,
        api_url,
        socket_url,
        json: cli.json,
        daemon_socket: cli.daemon_socket,
        env_vars,
    };
    match cli.command {
        #[cfg(feature = "dev")]
        Command::Login { dev } => auth::login(&ctx, dev).await,
        #[cfg(not(feature = "dev"))]
        Command::Login {} => auth::login(&ctx, None).await,
        Command::Logout => auth::logout(&ctx).await,
        Command::Setup { tools, yes, link } => setup::run(&ctx, tools, yes, link).await,
        Command::Doctor => doctor::run(&ctx).await,
        Command::Whoami => auth::whoami(&ctx).await,
        Command::Rooms { command } => match command {
            None => chat::list_rooms(&ctx).await,
            Some(RoomsCommand::Create { name, topic }) => {
                chat::create_room(&ctx, &name, topic).await
            }
            Some(RoomsCommand::Add { room, handle, role }) => {
                chat::add_member(&ctx, &room, &handle, role).await
            }
        },
        Command::Send { room, text } => chat::send(&ctx, &room, &text).await,
        Command::Read { room, limit } => chat::read(&ctx, &room, limit).await,
        Command::Chat { room } => chat::chat(&ctx, &room).await,
        Command::Agent { command } => match command {
            AgentCommand::Local(cmd) => daemon::run_agent(&ctx, cmd).await,
            AgentCommand::Token { handle } => agents::token(&ctx, &handle).await,
            AgentCommand::Pause { handle, length } => {
                agents::pause(&ctx, &handle, length.as_deref()).await
            }
            AgentCommand::Resume { handle } => agents::resume(&ctx, &handle).await,
            AgentCommand::Untaint { handle } => agents::untaint(&ctx, &handle).await,
            AgentCommand::Up {
                handle,
                harness,
                allow,
                permission_mode,
            } => {
                let opts = runner::UpOptions {
                    harness,
                    allow,
                    permission_mode,
                };
                runner::up(&ctx, &handle, opts).await
            }
        },
        Command::Mcp {
            command:
                McpCommand::Add {
                    handle,
                    print,
                    user,
                },
        } => agents::mcp_add(&ctx, &handle, print, user).await,
        Command::Mcp {
            command: McpCommand::Call { tool, args },
        } => tool::run(&ctx, &tool, args.as_deref()).await,
        Command::Mcp {
            command: McpCommand::Tools,
        } => tool::tools(&ctx).await,
        Command::Task { command } => match command {
            TaskCommand::Run {
                agent,
                prompt,
                room,
            } => tasks::run(&ctx, &agent, &prompt, room.as_deref()).await,
            TaskCommand::Ls => tasks::list(&ctx).await,
            TaskCommand::Attach { id } => tasks::attach(&ctx, &id).await,
        },
        Command::Approve { id } if daemon::is_decision_id(&id) => daemon::approve(&ctx, &id).await,
        Command::Approve { id } => tasks::approve(&ctx, &id).await,
        Command::Local(cmd) => daemon::run_local(&ctx, cmd).await,
        Command::Claude { agent, args } => harness::claude(&ctx, &agent, &args).await,
        Command::Codex { agent, args } => codex::launch(&ctx, &agent, &args).await,
        Command::Ui {
            demo,
            theme,
            no_intro,
        } => dash::run(dash::Opts {
            demo,
            mode: theme.map(|t| match t {
                ThemeArg::Light => dash::Mode::Light,
                ThemeArg::Dark => dash::Mode::Dark,
            }),
            no_intro,
            socket: ctx.daemon_socket.clone(),
            account: creds::Credentials::load(&ctx.creds_path)
                .ok()
                .and_then(|c| c.handle)
                .map(|h| format!("@{}", h.trim_start_matches('@')))
                .unwrap_or_else(|| "not signed in".into()),
            server: ctx
                .api_url
                .trim_start_matches("https://")
                .trim_start_matches("http://")
                .to_owned(),
        }),
        Command::Hook {
            command: HookCommand::Inbox { handle, codex },
        } => hooks::inbox(&ctx, &handle, codex).await,
        Command::Hook {
            command: HookCommand::Listen { handle },
        } => hooks::listen(&ctx, &handle).await,
        Command::Hook {
            command: HookCommand::Typing { handle },
        } => hooks::typing(&ctx, &handle).await,
        Command::Hook {
            command: HookCommand::Gate { handle },
        } => hooks::gate(&ctx, &handle).await,
        Command::Hook {
            command: HookCommand::Taint { handle: _ },
        } => hooks::taint().await,
        Command::Hook {
            command: HookCommand::Start { handle },
        } => hooks::start(&ctx, &handle).await,
        Command::Hook {
            command: HookCommand::Exit { handle },
        } => hooks::exit(&ctx, &handle).await,
        Command::Hook {
            command: HookCommand::McpHeaders { handle },
        } => hooks::mcp_headers(&ctx, &handle).await,
        Command::Hook {
            command: HookCommand::Identity,
        } => hooks::identity(&ctx).await,
    }
}

#[cfg(unix)]
#[cfg(test)]
mod endpoint_tests {
    use super::{Server, endpoints};

    #[cfg(not(feature = "dev"))]
    #[test]
    fn production_is_cortadis_com_only() {
        assert_eq!(Server::DEFAULT, Server::Prod);
        assert_eq!(
            endpoints(Server::Prod, None, None).unwrap(),
            (
                "https://api.cortadis.com".into(),
                "wss://ws.cortadis.com/v1/socket".into()
            )
        );
        // What hooks written by older versions pass.
        assert!(
            endpoints(
                Server::Prod,
                Some("https://api.cortadis.com/".into()),
                Some("wss://ws.cortadis.com/v1/socket".into())
            )
            .is_ok()
        );
        // The daemon's socket path in CORTADIS_SOCKET is not a WebSocket URL.
        assert!(endpoints(Server::Prod, None, Some("/tmp/daemon.sock".into())).is_ok());
        assert!(endpoints(Server::Prod, Some("http://localhost:8090".into()), None).is_err());
        assert!(endpoints(Server::Prod, Some("https://api.cortadis.dev".into()), None).is_err());
        assert!(
            endpoints(
                Server::Prod,
                None,
                Some("wss://wss.cortadis.dev/v1/socket".into())
            )
            .is_err()
        );
        use clap::ValueEnum;
        assert_eq!(Server::value_variants(), &[Server::Prod]);
        assert!(Server::from_str("staging", true).is_err());
        assert!(Server::from_str("local", true).is_err());
    }

    #[cfg(feature = "dev")]
    #[test]
    fn development_defaults_to_cortadis_dev() {
        assert_eq!(Server::DEFAULT, Server::Dev);
        assert_eq!(
            endpoints(Server::Dev, None, None).unwrap(),
            (
                "https://api.cortadis.dev".into(),
                "wss://wss.cortadis.dev/v1/socket".into()
            )
        );
        assert_eq!(
            endpoints(Server::Local, None, None).unwrap().0,
            "http://localhost:8090"
        );
        assert_eq!(
            endpoints(Server::Dev, Some("https://api.cortadis.dev/".into()), None)
                .unwrap()
                .1,
            "wss://wss.cortadis.dev/v1/socket"
        );
        assert_eq!(
            endpoints(Server::Dev, Some("http://localhost:8090".into()), None)
                .unwrap()
                .1,
            "ws://localhost:8091/v1/socket"
        );
        assert_eq!(
            endpoints(Server::Dev, None, Some("wss://x/v1/socket".into()))
                .unwrap()
                .1,
            "wss://x/v1/socket"
        );
        use clap::ValueEnum;
        assert_eq!(Server::value_variants(), &[Server::Dev, Server::Local]);
        assert_eq!(Server::from_str("staging", true).unwrap(), Server::Dev);
        assert!(Server::from_str("prod", true).is_err());
    }
}
