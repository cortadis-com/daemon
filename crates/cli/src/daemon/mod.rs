//! The CLI as a client of the local daemon (cortadis-com/daemon): `daemon ...`,
//! `agent create|update|ls|inspect|rm|join|leave|move|trust-git`, `run|stop|restart|cancel|ps|logs|prompt|exec|attach`,
//! `decisions|decide|deny`, `harness ls|enable|disable|login|logout`, `transcripts|transcript`,
//! plus `completions` and `man`.
//!
//! Every command prints a table or a line by default and JSON with `--json`, fails with
//! a stable exit code (see [`fail::exit`]) and says what to do next.

pub mod conn;
pub mod fail;
pub mod service;
pub mod spec;
pub mod stream;
pub mod view;

use crate::{Ctx, ui};
use clap::{Args, Subcommand};
use conn::Conn;
use cortadis_daemon_protocol::agent::{
    AgentInfo, CreateParams, GitChange, GitDiff, ListParams, MoveParams, NameParams, PromptParams,
    RmParams, RoomParams, RunParams, UpdateParams,
};
use cortadis_daemon_protocol::decision::{Decision, DecisionAnswerParams, DecisionListParams};
use cortadis_daemon_protocol::harness::{
    HarnessListParams, HarnessLoginParams, HarnessNameParams, HarnessSetParams,
};
use cortadis_daemon_protocol::methods;
use cortadis_daemon_protocol::transcript::{self, TranscriptListParams};
use fail::Failure;

/// The daemon binary this build pairs with: `cortadisd`, or `cortadisd-dev`.
pub const DAEMON: &str = cortadis_daemon_protocol::FLAVOR.daemon_bin;
use serde::Serialize;
use serde_json::json;
use spec::{CreateSpec, UpdateSpec};
use std::io::{BufRead, IsTerminal, Read};
use std::path::{Path, PathBuf};

pub type Result<T> = std::result::Result<T, Failure>;

/// Top-level commands that talk to the daemon.
#[derive(Subcommand)]
pub enum LocalCommand {
    /// Control the local daemon: status, logs, restart, doctor.
    #[command(
        after_help = "Examples:\n  cortadis daemon status\n  cortadis daemon logs -f\n  cortadis daemon doctor"
    )]
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
    /// Start an agent's session; with spec flags, create the agent first.
    #[command(
        after_help = "Examples:\n  cortadis run reviewer\n  cortadis run scratch --harness codex --dir . --rm -p \"run the tests\"\n  cortadis run reviewer --queue"
    )]
    Run {
        #[command(flatten)]
        spec: CreateSpec,
        /// Remove the agent when its session ends.
        #[arg(long)]
        rm: bool,
        /// Wait for a free slot instead of failing when the machine is at its cap.
        #[arg(long)]
        queue: bool,
        /// First prompt for the session.
        #[arg(long, short = 'p', value_name = "TEXT")]
        prompt: Option<String>,
        /// Start a new harness session instead of resuming the agent's last one.
        #[arg(long)]
        fresh: bool,
    },
    /// Stop agents' sessions (or take them out of the queue).
    #[command(after_help = "Example:\n  cortadis stop reviewer")]
    Stop {
        #[arg(required = true, value_name = "NAME")]
        names: Vec<String>,
    },
    /// Stop and start agents' sessions.
    #[command(after_help = "Example:\n  cortadis restart reviewer")]
    Restart {
        #[arg(required = true, value_name = "NAME")]
        names: Vec<String>,
    },
    /// Interrupt the turn an agent is working on; it stays running and takes the next
    /// prompt. Decisions it was waiting on are cancelled.
    #[command(after_help = "Example:\n  cortadis cancel reviewer")]
    Cancel { name: String },
    /// The harnesses this machine knows: installed, supported, signed in; turn them on or off.
    #[command(
        after_help = "Examples:\n  cortadis harness ls\n  cortadis harness ls --probe --json\n  cortadis harness disable codex"
    )]
    Harness {
        #[command(subcommand)]
        command: HarnessCommand,
    },
    /// Running and queued agents; `-a` for all.
    #[command(after_help = "Examples:\n  cortadis ps\n  cortadis ps -a --json")]
    Ps {
        /// Include agents that are not running.
        #[arg(short, long)]
        all: bool,
    },
    /// An agent's session log.
    #[command(
        after_help = "Examples:\n  cortadis logs reviewer -n 50\n  cortadis logs -f reviewer"
    )]
    Logs(LogsArgs),
    /// Send a prompt to an agent, starting its session if needed. Reads stdin without TEXT.
    #[command(
        after_help = "Examples:\n  cortadis prompt reviewer \"review the open PR\"\n  git diff | cortadis prompt reviewer"
    )]
    Prompt {
        name: String,
        /// The prompt; words are joined with spaces. Leave out to read stdin.
        text: Vec<String>,
        /// Queue the session if the machine is at its cap.
        #[arg(long)]
        queue: bool,
    },
    /// Run a command, or a shell, inside the agent's sandbox: see what it sees.
    /// `--env KEY=VALUE` adds environment variables for the command.
    #[command(
        after_help = "Examples:\n  cortadis exec -it reviewer\n  cortadis exec --env DEBUG=1 reviewer -- make test\n  cortadis exec reviewer -- git status\n  echo hi | cortadis exec -i reviewer -- cat"
    )]
    Exec {
        /// Keep stdin open and send it to the command.
        #[arg(short, long)]
        interactive: bool,
        /// Give the command a terminal (raw mode; resizes follow yours).
        #[arg(short, long)]
        tty: bool,
        name: String,
        /// The command and its arguments, after `--`. Leave out for a shell.
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Follow a running agent's session and prompt it from stdin.
    #[command(
        after_help = "Examples:\n  cortadis attach reviewer\n  cortadis attach --read-only reviewer"
    )]
    Attach {
        name: String,
        /// Only watch; stdin is not sent.
        #[arg(long)]
        read_only: bool,
    },
    /// Decisions agents are waiting on: permissions, questions, plans, trust gates.
    #[command(
        after_help = "Examples:\n  cortadis decisions\n  cortadis decisions --agent reviewer --json"
    )]
    Decisions {
        /// Only this agent's.
        #[arg(long, value_name = "NAME")]
        agent: Option<String>,
    },
    /// Answer a decision with one of its options, or free text.
    #[command(
        after_help = "Examples:\n  cortadis decide dec-3 allow-once\n  cortadis decide dec-4 --text \"use the staging database\""
    )]
    Decide {
        id: String,
        /// An option id (`cortadis decisions` lists them).
        option: Option<String>,
        /// A free-text answer, for questions that take one.
        #[arg(long)]
        text: Option<String>,
    },
    /// Deny a decision (a shortcut for permissions).
    #[command(after_help = "Example:\n  cortadis deny dec-3")]
    Deny { id: String },
    /// An agent's session transcripts, newest first. They stay on this machine,
    /// encrypted, unless the agent's `--sync` is on.
    #[command(
        after_help = "Examples:\n  cortadis transcripts reviewer\n  cortadis transcripts reviewer --json"
    )]
    Transcripts { name: String },
    /// One session transcript. `--export md` or `--export jsonl` prints the whole of it
    /// for a file.
    #[command(
        after_help = "Examples:\n  cortadis transcript reviewer\n  cortadis transcript reviewer 1767312245-3\n  cortadis transcript reviewer last --export md > session.md\n  cortadis transcript reviewer 3 --export jsonl"
    )]
    Transcript {
        name: String,
        /// A transcript id from `cortadis transcripts`, a session number, or `last`.
        #[arg(default_value = "last")]
        session: String,
        /// Print it as Markdown or JSON lines.
        #[arg(long, value_enum, value_name = "FORMAT")]
        export: Option<ExportFormat>,
    },
    /// Print shell completions.
    #[command(
        after_help = "Examples:\n  cortadis completions zsh > ~/.zfunc/_cortadis\n  cortadis completions bash > /etc/bash_completion.d/cortadis\n  cortadis completions fish > ~/.config/fish/completions/cortadis.fish"
    )]
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Write man pages for every command into a folder.
    #[command(hide = true)]
    Man { dir: PathBuf },
}

#[derive(Args)]
pub struct LogsArgs {
    pub name: String,
    /// Keep printing new lines.
    #[arg(short, long)]
    pub follow: bool,
    /// Only the last N lines.
    #[arg(short = 'n', long, value_name = "N")]
    pub tail: Option<u32>,
}

#[derive(Subcommand)]
pub enum HarnessCommand {
    /// Every known harness: its CLI and version, its ACP adapter and version, whether that
    /// version is supported, and (with `--probe`) whether it is signed in.
    #[command(after_help = "Examples:\n  cortadis harness ls\n  cortadis harness ls --probe")]
    Ls {
        /// Also start each ready harness briefly to ask whether it is signed in.
        #[arg(long)]
        probe: bool,
    },
    /// Allow agents to run on a harness again.
    #[command(after_help = "Example:\n  cortadis harness enable codex")]
    Enable { name: String },
    /// Refuse new sessions on a harness (running ones keep going). Saved in daemon.toml.
    #[command(after_help = "Example:\n  cortadis harness disable codex")]
    Disable { name: String },
    /// Store the sign-in token sandboxed agents of a harness use (the sandbox hides the
    /// Keychain). Reads it from stdin, or asks for it without echoing. Kept in the daemon's
    /// keychain entry; never printed.
    #[command(
        after_help = "Examples:\n  claude setup-token            # then paste the token:\n  cortadis harness login claude-code\n  pbpaste | cortadis harness login codex\n  pbpaste | cortadis harness login pi"
    )]
    Login { name: String },
    /// Forget a harness's stored sign-in token.
    #[command(after_help = "Example:\n  cortadis harness logout claude-code")]
    Logout { name: String },
}

#[derive(Subcommand)]
pub enum DaemonCommand {
    /// Is the daemon running, and what is it doing. Exits 3 when it isn't running.
    #[command(after_help = "Example:\n  cortadis daemon status --json")]
    Status,
    /// The daemon's own log.
    #[command(after_help = "Examples:\n  cortadis daemon logs\n  cortadis daemon logs -f -n 20")]
    Logs {
        #[arg(short, long)]
        follow: bool,
        /// Only the last N lines.
        #[arg(short = 'n', long, value_name = "N", default_value_t = 100)]
        tail: usize,
    },
    /// Stop the daemon and start it again (starts it when it isn't running).
    #[command(after_help = "Example:\n  cortadis daemon restart")]
    Restart,
    /// Check the daemon, its socket, protocol, keychain and harnesses. Exits 1 on a failure.
    #[command(after_help = "Example:\n  cortadis daemon doctor --json")]
    Doctor,
    /// Install the daemon as a login service (launchd on macOS, a systemd user unit on
    /// Linux) and start it. Works whether or not the daemon is running.
    #[command(
        after_help = "Examples:\n  cortadis daemon install\n  cortadis daemon install --exe /usr/local/bin/cortadisd"
    )]
    Install {
        /// The cortadisd binary the service starts (default: the running daemon's, else the one on PATH).
        #[arg(long, value_name = "PATH")]
        exe: Option<PathBuf>,
    },
    /// Stop and remove the login service.
    #[command(after_help = "Example:\n  cortadis daemon uninstall")]
    Uninstall,
    /// Report a problem with a harness (coming with #374).
    #[command(after_help = "Example:\n  cortadis daemon report claude-code")]
    Report { harness: String },
}

/// `agent` subcommands served by the daemon, flattened into `cortadis agent`.
#[derive(Subcommand)]
pub enum AgentLocal {
    /// Create an agent: the Cortadis agent `@you/<name>`, running on this machine with the
    /// harness (nothing runs yet). Every spec field is a flag. Needs `cortadis login`; it
    /// shows up in the web app at once. Without `--harness` or `-f`, creates only the
    /// Cortadis agent, bound to no machine; run it on one later with `--harness`.
    #[command(
        after_help = "Examples:\n  cortadis agent create reviewer --harness claude-code --dir ~/src/app --room '#eng'\n  cortadis agent create reviewer --harness codex --worktree auto --cpus 2 --memory 4G --trust org=process,outside=approval\n  cortadis agent create -f reviewer.toml\n  cortadis agent create reviewer --harness claude-code --move   # it ran on another machine\n  cortadis agent create helper                                  # Cortadis only, no machine"
    )]
    Create {
        #[command(flatten)]
        spec: CreateSpec,
        /// Without a harness: the Cortadis agent's display name.
        #[arg(long)]
        display_name: Option<String>,
        /// When the Cortadis agent runs on another machine, move it here (like `agent move`).
        #[arg(long = "move")]
        move_here: bool,
    },
    /// Change spec fields; the rest stay as they are. Applies from the next session.
    #[command(
        after_help = "Examples:\n  cortadis agent update reviewer --isolation vm --network none\n  cortadis agent update reviewer --room '#ops' --room-rm '#eng' --env-rm DEBUG\n  cortadis agent update reviewer --cpus unset --memory unset"
    )]
    Update {
        /// The agent to change.
        agent: String,
        #[command(flatten)]
        spec: UpdateSpec,
    },
    /// All your Cortadis agents: the ones on this machine (harness, state), on other
    /// machines, and Cortadis only (on no machine). `cortadis ps` shows what runs here.
    #[command(after_help = "Examples:\n  cortadis agent ls\n  cortadis agent ls --json")]
    Ls {
        /// Kept for scripts; every agent is listed.
        #[arg(short, long, hide = true)]
        all: bool,
        /// Kept for scripts; every agent is listed.
        #[arg(long, hide = true)]
        cloud: bool,
    },
    /// An agent's spec and state. `--format toml` prints a spec `agent create -f` reads back.
    #[command(
        after_help = "Examples:\n  cortadis agent inspect reviewer\n  cortadis agent inspect reviewer --format toml > reviewer.toml"
    )]
    Inspect {
        name: String,
        #[arg(long, value_enum)]
        format: Option<SpecFormat>,
    },
    /// Remove agents from this machine (their sessions are stopped first). The Cortadis
    /// agent stays, with its rooms and history, bound to no machine; `--retire` deletes it.
    #[command(
        after_help = "Examples:\n  cortadis agent rm scratch\n  cortadis agent rm scratch --retire"
    )]
    Rm {
        #[arg(required = true, value_name = "NAME")]
        names: Vec<String>,
        /// Also retire the Cortadis agent (its identity goes; this can't be undone).
        #[arg(long)]
        retire: bool,
    },
    /// Add an agent to a room.
    #[command(after_help = "Example:\n  cortadis agent join reviewer '#eng'")]
    Join { name: String, room: String },
    /// Take an agent out of a room.
    #[command(after_help = "Example:\n  cortadis agent leave reviewer '#eng'")]
    Leave { name: String, room: String },
    /// Bind an agent to another machine; it then refuses to run here.
    #[command(after_help = "Example:\n  cortadis agent move reviewer --to studio")]
    Move {
        name: String,
        /// The target machine's name.
        #[arg(long, value_name = "MACHINE")]
        to: String,
    },
    /// Show git settings that changed since the last sandboxed session and, after
    /// confirmation, accept them as the new baseline.
    #[command(
        after_help = "Examples:\n  cortadis agent trust-git reviewer\n  cortadis agent trust-git reviewer --yes"
    )]
    TrustGit {
        name: String,
        /// Accept without asking (for scripts).
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ExportFormat {
    #[value(alias = "markdown")]
    Md,
    Jsonl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum SpecFormat {
    Toml,
    Json,
}

fn print_json<T: Serialize>(v: &T) {
    crate::out!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

fn socket(ctx: &Ctx) -> Result<PathBuf> {
    Ok(conn::paths(ctx.daemon_socket.as_ref())?.socket)
}

fn open(ctx: &Ctx) -> Result<Conn> {
    Conn::open(&socket(ctx)?)
}

/// One agent changed: JSON, or a confirmation line.
fn done(ctx: &Ctx, info: &AgentInfo, verb: &str) {
    if ctx.json {
        print_json(info);
    } else {
        crate::out!(
            "{}",
            ui::ok(format!(
                "{verb} {}  {}",
                ui::paint(ui::STRONG, &info.spec.name),
                ui::paint(view::state_style(info.state), view::state_name(info.state))
            ))
        );
    }
}

pub async fn run_local(ctx: &Ctx, cmd: LocalCommand) -> anyhow::Result<()> {
    local(ctx, cmd).map_err(anyhow::Error::new)
}

pub async fn run_agent(ctx: &Ctx, cmd: AgentLocal) -> anyhow::Result<()> {
    // The cloud fallbacks stay async.
    match cmd {
        AgentLocal::Create {
            spec, display_name, ..
        } if ctx.env_vars.is_empty() && !spec.0.any() => {
            let name = spec
                .0
                .name
                .ok_or_else(|| Failure::usage("missing the agent's NAME"))?;
            crate::agents::create(ctx, &name, display_name).await?;
            if !ctx.json {
                crate::out!(
                    "{}",
                    ui::info(format!(
                        "It runs on no machine yet. To run it on this one, add a harness: {}",
                        ui::cmd(&format!(
                            "{} agent create {name} --harness claude-code",
                            cortadis_daemon_protocol::FLAVOR.cli_bin
                        ))
                    ))
                );
            }
            Ok(())
        }
        AgentLocal::Ls { .. } => {
            match open(ctx).and_then(|mut c| c.call::<methods::AgentDirectory>(&(), None)) {
                Ok(dir) => {
                    if ctx.json {
                        print_json(&dir);
                    } else {
                        view::directory(&dir);
                    }
                    Ok(())
                }
                // No daemon (or one from before `agent.directory`): Cortadis's list alone.
                Err(f) if f.kind == "DAEMON_NOT_RUNNING" || f.kind == "UNSUPPORTED" => {
                    if !ctx.json {
                        crate::out!(
                            "{}",
                            ui::muted(format!(
                                "{}; showing your Cortadis agents without this machine's",
                                f.message
                            ))
                        );
                    }
                    crate::agents::list(ctx).await
                }
                Err(f) => Err(anyhow::Error::new(f)),
            }
        }
        cmd => agent(ctx, cmd).map_err(anyhow::Error::new),
    }
}

fn agent(ctx: &Ctx, cmd: AgentLocal) -> Result<()> {
    match cmd {
        AgentLocal::Create {
            spec,
            display_name,
            move_here,
        } => {
            if display_name.is_some() {
                return Err(Failure::usage(
                    "--display-name is for an agent without a harness; leave out the spec flags or --display-name",
                ));
            }
            let spec = spec.0.with_env(&ctx.env_vars).to_spec()?;
            let name = spec.name.clone();
            let info = open(ctx)?
                .call::<methods::AgentCreate>(&CreateParams { spec, move_here }, Some(&name))?;
            done(ctx, &info, "Created");
            if !ctx.json {
                if let Some(c) = &info.cortadis {
                    crate::out!(
                        "{}",
                        ui::muted(format!(
                            "It is {} on Cortadis, bound to this machine ({}).",
                            c.handle, info.machine
                        ))
                    );
                }
                crate::out!(
                    "{}",
                    ui::info(format!(
                        "Start it with {}",
                        ui::cmd(&format!("cortadis run {name}"))
                    ))
                );
            }
            Ok(())
        }
        AgentLocal::Update { agent, spec } => {
            let spec = spec.0.with_env(&ctx.env_vars);
            let mut c = open(ctx)?;
            let current = if spec.needs_current() {
                Some(
                    c.call::<methods::AgentGet>(
                        &NameParams {
                            name: agent.clone(),
                        },
                        Some(&agent),
                    )?
                    .spec,
                )
            } else {
                None
            };
            let patch = spec.to_patch(current.as_ref())?;
            if patch.is_empty() {
                return Err(Failure::usage(
                    "nothing to change; pass a spec flag (see `cortadis agent update --help`)",
                ));
            }
            let info = c.call::<methods::AgentUpdate>(
                &UpdateParams {
                    name: agent.clone(),
                    patch,
                },
                Some(&agent),
            )?;
            done(ctx, &info, "Updated");
            Ok(())
        }
        AgentLocal::Ls { .. } => unreachable!("agent ls is served in run_agent"),
        AgentLocal::Inspect { name, format } => {
            let info = open(ctx)?
                .call::<methods::AgentGet>(&NameParams { name: name.clone() }, Some(&name))?;
            match format {
                Some(SpecFormat::Toml) => crate::out!("{}", spec::to_toml(&info.spec).trim_end()),
                Some(SpecFormat::Json) => print_json(&info.spec),
                None if ctx.json => print_json(&info),
                None => view::inspect(&info),
            }
            Ok(())
        }
        AgentLocal::Rm { names, retire } => {
            let mut c = open(ctx)?;
            for n in &names {
                c.call::<methods::AgentRm>(
                    &RmParams {
                        name: n.clone(),
                        retire,
                    },
                    Some(n),
                )?;
                if !ctx.json {
                    let how = if retire {
                        "; its Cortadis agent is retired"
                    } else {
                        "; its Cortadis agent stays, on no machine"
                    };
                    crate::out!(
                        "{}",
                        ui::ok(format!("Removed {}{how}", ui::paint(ui::STRONG, n)))
                    );
                }
            }
            if ctx.json {
                print_json(&json!({ "removed": names }));
            }
            Ok(())
        }
        AgentLocal::Join { name, room } => {
            let info = open(ctx)?.call::<methods::AgentJoin>(
                &RoomParams {
                    name: name.clone(),
                    room: room.clone(),
                },
                Some(&name),
            )?;
            done(ctx, &info, &format!("Added to {room}:"));
            Ok(())
        }
        AgentLocal::Leave { name, room } => {
            let info = open(ctx)?.call::<methods::AgentLeave>(
                &RoomParams {
                    name: name.clone(),
                    room: room.clone(),
                },
                Some(&name),
            )?;
            done(ctx, &info, &format!("Left {room}:"));
            Ok(())
        }
        AgentLocal::TrustGit { name, yes } => trust_git(ctx, &name, yes),
        AgentLocal::Move { name, to } => {
            let info = open(ctx)?.call::<methods::AgentMove>(
                &MoveParams {
                    name: name.clone(),
                    to: to.clone(),
                },
                Some(&name),
            )?;
            done(ctx, &info, &format!("Moved to {to}:"));
            Ok(())
        }
    }
}

fn trust_git(ctx: &Ctx, name: &str, yes: bool) -> Result<()> {
    let mut c = open(ctx)?;
    let diff = c.call::<methods::AgentGitDiff>(
        &NameParams {
            name: name.to_string(),
        },
        Some(name),
    )?;
    if !ctx.json {
        print_git_diff(&diff);
    }
    if diff.changes.is_empty() {
        let accepted = c.call::<methods::AgentTrustGit>(
            &NameParams {
                name: name.to_string(),
            },
            Some(name),
        )?;
        if ctx.json {
            print_json(&accepted);
        } else {
            crate::out!(
                "{}",
                ui::ok(format!(
                    "Git settings for {} are unchanged; baseline refreshed",
                    ui::paint(ui::STRONG, name)
                ))
            );
        }
        return Ok(());
    }
    if !yes {
        if ctx.json || !std::io::stdin().is_terminal() {
            return Err(Failure::usage(
                "trust-git asks before accepting; pass --yes for scripts",
            ));
        }
        eprint!("Accept these git settings for {name}? [y/N] ");
        let _ = std::io::Write::flush(&mut std::io::stderr());
        let mut answer = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut answer)
            .map_err(|e| Failure::usage(format!("reading the answer: {e}")))?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            crate::out!("{}", ui::info("Left as it was."));
            return Ok(());
        }
    }
    let accepted = c.call::<methods::AgentTrustGit>(
        &NameParams {
            name: name.to_string(),
        },
        Some(name),
    )?;
    if ctx.json {
        print_json(&accepted);
    } else {
        crate::out!(
            "{}",
            ui::ok(format!(
                "Accepted the git settings for {}; the next sandboxed session can start",
                ui::paint(ui::STRONG, name)
            ))
        );
    }
    Ok(())
}

fn print_git_diff(diff: &GitDiff) {
    if diff.changes.is_empty() {
        crate::out!(
            "No git setting that runs code outside the sandbox changed in {}.",
            diff.workdir
        );
        return;
    }
    crate::out!(
        "Git settings in {} changed since {} last ran sandboxed:",
        diff.workdir,
        diff.agent
    );
    for c in &diff.changes {
        print_git_change(c);
    }
}

fn print_git_change(c: &GitChange) {
    match c.kind.as_str() {
        "key" => {
            let key = c.key.as_deref().unwrap_or("?");
            let old = c.old.as_deref().unwrap_or("(unset)");
            let new = c.new.as_deref().unwrap_or("(unset)");
            crate::out!("  {key}: {old} -> {new}");
            crate::out!("    {}", c.path);
        }
        "hook" => {
            let what = match (&c.old, &c.new) {
                (None, Some(_)) => "added",
                (Some(_), None) => "removed",
                _ => "changed",
            };
            crate::out!("  hook {what}: {}", c.path);
            if let Some(d) = &c.diff {
                for line in d.lines() {
                    crate::out!("    {line}");
                }
            }
        }
        _ => {
            crate::out!("  file {}: {:?} -> {:?}", c.path, c.old, c.new);
        }
    }
}

fn ps(ctx: &Ctx, all: bool) -> Result<()> {
    let mut c = open(ctx)?;
    let status = c.call::<methods::DaemonStatus>(&(), None).ok();
    let list = c.call::<methods::AgentList>(&ListParams { all }, None)?;
    if ctx.json {
        print_json(&list);
    } else {
        if let Some(s) = &status {
            view::account_header(s);
        }
        view::ps(&list, all);
    }
    Ok(())
}

fn read_stdin() -> Result<String> {
    let mut s = String::new();
    std::io::stdin()
        .read_to_string(&mut s)
        .map_err(|e| Failure::usage(format!("reading stdin: {e}")))?;
    Ok(s)
}

fn local(ctx: &Ctx, cmd: LocalCommand) -> Result<()> {
    match cmd {
        LocalCommand::Daemon { command } => {
            let paths = conn::paths(ctx.daemon_socket.as_ref())?;
            match command {
                DaemonCommand::Status => service::status(ctx, &paths),
                DaemonCommand::Logs { follow, tail } => service::logs(ctx, &paths, follow, tail),
                DaemonCommand::Restart => service::restart(ctx, &paths),
                DaemonCommand::Doctor => service::doctor(ctx, &paths),
                DaemonCommand::Install { exe } => service::install(ctx, &paths, exe),
                DaemonCommand::Uninstall => service::uninstall(ctx, &paths),
                DaemonCommand::Report { .. } => Err(Failure::not_yet(
                    "cortadis daemon report",
                    "cortadis-com/cortadis#374",
                )),
            }
        }
        LocalCommand::Run {
            spec,
            rm,
            queue,
            prompt,
            fresh,
        } => {
            let spec = spec.0.with_env(&ctx.env_vars);
            let (name, spec) = if spec.any() {
                let s = spec.to_spec()?;
                (s.name.clone(), Some(s))
            } else {
                (
                    spec.name
                        .clone()
                        .ok_or_else(|| Failure::usage("missing the agent's NAME"))?,
                    None,
                )
            };
            let info = open(ctx)?.call::<methods::AgentRun>(
                &RunParams {
                    name: name.clone(),
                    spec,
                    rm,
                    queue,
                    prompt,
                    fresh,
                },
                Some(&name),
            )?;
            done(ctx, &info, "Started");
            if !ctx.json {
                crate::out!(
                    "{}",
                    ui::info(format!(
                        "Follow it with {}",
                        ui::cmd(&format!("cortadis logs -f {name}"))
                    ))
                );
            }
            Ok(())
        }
        LocalCommand::Stop { names } => each(ctx, &names, "Stopped", |c, n| {
            c.call::<methods::AgentStop>(&NameParams { name: n.into() }, Some(n))
        }),
        LocalCommand::Restart { names } => each(ctx, &names, "Restarted", |c, n| {
            c.call::<methods::AgentRestart>(&NameParams { name: n.into() }, Some(n))
        }),
        LocalCommand::Cancel { name } => {
            let info = open(ctx)?
                .call::<methods::AgentCancel>(&NameParams { name: name.clone() }, Some(&name))?;
            if ctx.json {
                print_json(&info);
            } else if info.session.as_ref().is_some_and(|s| s.busy) {
                done(ctx, &info, "Cancelling the turn of");
            } else {
                crate::out!(
                    "{}",
                    ui::info(format!("{name} has no turn running; nothing to cancel"))
                );
            }
            Ok(())
        }
        LocalCommand::Harness { command } => harness(ctx, command),
        LocalCommand::Ps { all } => ps(ctx, all),
        LocalCommand::Logs(a) => stream::logs(ctx, &socket(ctx)?, &a.name, a.follow, a.tail),
        LocalCommand::Prompt { name, text, queue } => {
            let text = if text.is_empty() || text == ["-"] {
                if std::io::stdin().is_terminal() {
                    return Err(Failure::usage("no prompt given").hint(format!(
                        "pass it as an argument: cortadis prompt {name} \"...\""
                    )));
                }
                read_stdin()?
            } else {
                text.join(" ")
            };
            let info = open(ctx)?.call::<methods::AgentPrompt>(
                &PromptParams {
                    name: name.clone(),
                    text,
                    queue,
                    origin: None,
                    requested_by: None,
                },
                Some(&name),
            )?;
            done(ctx, &info, "Prompted");
            Ok(())
        }
        LocalCommand::Exec {
            interactive,
            tty,
            name,
            command,
        } => stream::exec(
            &socket(ctx)?,
            &name,
            stream::ExecOpts {
                interactive,
                tty,
                command,
                env: ctx.env_vars.clone(),
            },
        ),
        LocalCommand::Attach { name, read_only } => {
            stream::attach(ctx, &socket(ctx)?, &name, read_only)
        }
        LocalCommand::Decisions { agent } => {
            let list = open(ctx)?.call::<methods::DecisionList>(
                &DecisionListParams {
                    agent: agent.clone(),
                },
                agent.as_deref(),
            )?;
            if ctx.json {
                print_json(&list);
            } else {
                view::decisions(&list);
            }
            Ok(())
        }
        LocalCommand::Decide { id, option, text } => {
            if option.is_none() && text.is_none() {
                return Err(Failure::usage("give an OPTION or --text")
                    .hint("`cortadis decisions` lists each decision's options"));
            }
            answer(ctx, &id, option, text)
        }
        LocalCommand::Deny { id } => shortcut(ctx, &id, false),
        LocalCommand::Transcripts { name } => {
            let list = open(ctx)?.call::<methods::TranscriptList>(
                &TranscriptListParams {
                    agent: name.clone(),
                },
                Some(&name),
            )?;
            if ctx.json {
                print_json(&list);
            } else {
                view::transcripts(&name, &list);
            }
            Ok(())
        }
        LocalCommand::Transcript {
            name,
            session,
            export,
        } => transcript(ctx, &name, &session, export),
        LocalCommand::Completions { shell } => {
            let mut cmd = <crate::Cli as clap::CommandFactory>::command();
            clap_complete::generate(
                shell,
                &mut cmd,
                cortadis_daemon_protocol::FLAVOR.cli_bin,
                &mut std::io::stdout(),
            );
            Ok(())
        }
        LocalCommand::Man { dir } => man(&dir),
    }
}

/// `transcript`: an export as is, or every record (paged) as JSON or lines.
fn transcript(ctx: &Ctx, name: &str, session: &str, export: Option<ExportFormat>) -> Result<()> {
    let mut c = open(ctx)?;
    if let Some(f) = export {
        let format = match f {
            ExportFormat::Md => transcript::ExportFormat::Markdown,
            ExportFormat::Jsonl => transcript::ExportFormat::Jsonl,
        };
        let r = c.call::<methods::TranscriptExport>(
            &transcript::TranscriptExportParams {
                agent: name.into(),
                session: session.into(),
                format,
            },
            Some(name),
        )?;
        crate::out!("{}", r.content.trim_end_matches('\n'));
        return Ok(());
    }
    let mut page = c.call::<methods::TranscriptGet>(
        &transcript::TranscriptGetParams {
            agent: name.into(),
            session: session.into(),
            from: None,
            limit: None,
        },
        Some(name),
    )?;
    // Later pages by id, so a session that keeps running does not shift them.
    let id = page.info.id.clone();
    while let Some(from) = page.next {
        let more = c.call::<methods::TranscriptGet>(
            &transcript::TranscriptGetParams {
                agent: name.into(),
                session: id.clone(),
                from: Some(from),
                limit: None,
            },
            Some(name),
        )?;
        page.records.extend(more.records);
        page.next = more.next;
    }
    if ctx.json {
        print_json(&page);
    } else {
        view::transcript(name, &page.info, &page.records);
    }
    Ok(())
}

fn harness(ctx: &Ctx, cmd: HarnessCommand) -> Result<()> {
    match cmd {
        HarnessCommand::Ls { probe } => {
            let list =
                open(ctx)?.call::<methods::HarnessList>(&HarnessListParams { probe }, None)?;
            if ctx.json {
                print_json(&list);
            } else {
                view::harnesses(&list, probe);
            }
            Ok(())
        }
        HarnessCommand::Enable { name } => set_harness(ctx, &name, true),
        HarnessCommand::Disable { name } => set_harness(ctx, &name, false),
        HarnessCommand::Login { name } => {
            let token = read_token(&name)?;
            let h = open(ctx)?
                .call::<methods::HarnessLogin>(&HarnessLoginParams { name, token }, None)?;
            if ctx.json {
                print_json(&h);
            } else {
                let var = h.token_env.as_deref().unwrap_or("its token variable");
                crate::out!(
                    "{}",
                    ui::ok(format!(
                        "Stored a sign-in token for {}; sandboxed agents get it as {var}",
                        ui::paint(ui::STRONG, &h.name)
                    ))
                );
            }
            Ok(())
        }
        HarnessCommand::Logout { name } => {
            let h = open(ctx)?.call::<methods::HarnessLogout>(&HarnessNameParams { name }, None)?;
            if ctx.json {
                print_json(&h);
            } else {
                crate::out!(
                    "{}",
                    ui::ok(format!(
                        "Removed the sign-in token for {}",
                        ui::paint(ui::STRONG, &h.name)
                    ))
                );
            }
            Ok(())
        }
    }
}

/// The token for `harness login`: stdin when piped, else a prompt that doesn't echo.
fn read_token(harness: &str) -> Result<String> {
    let token = if std::io::stdin().is_terminal() {
        let how = match harness {
            "claude-code" => " (from `claude setup-token`)",
            "codex" => " (an OpenAI API key)",
            "pi" => " (an Anthropic API key)",
            _ => "",
        };
        eprint!("Token for {harness}{how}: ");
        let _ = std::io::Write::flush(&mut std::io::stderr());
        let line =
            read_line_no_echo().map_err(|e| Failure::usage(format!("reading the token: {e}")))?;
        eprintln!();
        line
    } else {
        read_stdin()?
    };
    let token = token.trim().to_string();
    if token.is_empty() {
        return Err(Failure::usage("no token given").hint(format!(
            "paste it at the prompt, or pipe it: `... | cortadis harness login {harness}`"
        )));
    }
    Ok(token)
}

/// One line from the terminal with echo off, restored afterwards (also on Ctrl-C).
#[cfg(unix)]
fn read_line_no_echo() -> std::io::Result<String> {
    use std::io::BufRead;
    use std::os::fd::AsRawFd;
    let fd = std::io::stdin().as_raw_fd();
    // SAFETY: termios is plain data; tcgetattr fills it for a terminal fd.
    let mut old: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd, &mut old) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut quiet = old;
    quiet.c_lflag &= !libc::ECHO;
    quiet.c_lflag |= libc::ECHONL;
    struct Restore(i32, libc::termios);
    impl Drop for Restore {
        fn drop(&mut self) {
            unsafe { libc::tcsetattr(self.0, libc::TCSANOW, &self.1) };
        }
    }
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &quiet) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let _restore = Restore(fd, old);
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line)
}

#[cfg(not(unix))]
fn read_line_no_echo() -> std::io::Result<String> {
    use std::io::BufRead;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line)
}

fn set_harness(ctx: &Ctx, name: &str, enabled: bool) -> Result<()> {
    let h = open(ctx)?.call::<methods::HarnessSet>(
        &HarnessSetParams {
            name: name.into(),
            enabled: Some(enabled),
        },
        None,
    )?;
    if ctx.json {
        print_json(&h);
    } else if enabled {
        let (state, style) = view::harness_state(&h);
        crate::out!(
            "{}",
            ui::ok(format!(
                "Enabled {}  {}",
                ui::paint(ui::STRONG, &h.name),
                ui::paint(style, state)
            ))
        );
    } else {
        crate::out!(
            "{}",
            ui::ok(format!(
                "Disabled {}; new sessions on it are refused (running ones keep going)",
                ui::paint(ui::STRONG, &h.name)
            ))
        );
    }
    Ok(())
}

/// The same call for several agents, one connection.
fn each(
    ctx: &Ctx,
    names: &[String],
    verb: &str,
    f: impl Fn(&mut Conn, &str) -> Result<AgentInfo>,
) -> Result<()> {
    let mut c = open(ctx)?;
    let mut infos = Vec::new();
    for n in names {
        let info = f(&mut c, n)?;
        if !ctx.json {
            done(ctx, &info, verb);
        }
        infos.push(info);
    }
    if ctx.json {
        if infos.len() == 1 {
            print_json(&infos[0])
        } else {
            print_json(&infos)
        }
    }
    Ok(())
}

fn answer(ctx: &Ctx, id: &str, option: Option<String>, text: Option<String>) -> Result<()> {
    let a = open(ctx)?.call::<methods::DecisionAnswer>(
        &DecisionAnswerParams {
            id: id.into(),
            option: option.clone(),
            text,
            via: "cli".into(),
        },
        None,
    )?;
    if ctx.json {
        print_json(&a);
    } else {
        let what = a
            .option
            .clone()
            .or_else(|| a.text.as_ref().map(|t| format!("{t:?}")))
            .unwrap_or_default();
        crate::out!(
            "{}",
            ui::ok(format!(
                "Answered {} with {}",
                ui::paint(ui::STRONG, id),
                what
            ))
        );
    }
    Ok(())
}

const APPROVE: &[&str] = &[
    "allow",
    "approve",
    "yes",
    "accept",
    "allow_once",
    "allow-once",
];
const DENY: &[&str] = &["deny", "reject", "no", "refuse"];

/// The option `approve` or `deny` means for this decision: by ACP option kind first
/// (permission options carry it as their description), then by id.
pub(crate) fn pick(d: Option<&Decision>, approve: bool) -> String {
    let wanted = if approve { APPROVE } else { DENY };
    if let Some(d) = d {
        let kind = if approve { "allow_once" } else { "reject_once" };
        if let Some(o) = d
            .options
            .iter()
            .find(|o| o.description.as_deref() == Some(kind))
        {
            return o.id.clone();
        }
        for w in wanted {
            if let Some(o) = d.options.iter().find(|o| o.id == *w) {
                return o.id.clone();
            }
        }
        if let Some(o) = d
            .options
            .iter()
            .find(|o| wanted.iter().any(|w| o.id.starts_with(w)))
        {
            return o.id.clone();
        }
    }
    wanted[0].to_string()
}

/// `approve dc_...` / `deny dc_...`.
fn shortcut(ctx: &Ctx, id: &str, approve: bool) -> Result<()> {
    let list = open(ctx)?.call::<methods::DecisionList>(&DecisionListParams::default(), None)?;
    let option = pick(list.iter().find(|d| d.id == id), approve);
    answer(ctx, id, Some(option), None)
}

/// Daemon decision ids (`dec-12`, or `dc_...`); `cortadis approve` sends those here.
pub fn is_decision_id(id: &str) -> bool {
    id.starts_with("dc_")
        || id
            .strip_prefix("dec-")
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric()))
}

pub async fn approve(ctx: &Ctx, id: &str) -> anyhow::Result<()> {
    shortcut(ctx, id, true).map_err(anyhow::Error::new)
}

fn man(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| Failure::usage(format!("{}: {e}", dir.display())))?;
    let cmd = <crate::Cli as clap::CommandFactory>::command();
    clap_mangen::generate_to(cmd, dir)
        .map_err(|e| Failure::new("IO", fail::exit::ERROR, format!("{}: {e}", dir.display())))?;
    crate::err!(
        "{}",
        ui::ok(format!("Wrote man pages to {}", dir.display()))
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, Parser};
    use cortadis_daemon_protocol::agent::{FIELDS, FieldKind};

    fn sub<'a>(cmd: &'a clap::Command, path: &[&str]) -> &'a clap::Command {
        path.iter().fold(cmd, |c, name| {
            c.find_subcommand(name)
                .unwrap_or_else(|| panic!("no subcommand {name}"))
        })
    }

    fn has_long(cmd: &clap::Command, long: &str) -> bool {
        cmd.get_arguments().any(|a| a.get_long() == Some(long))
    }

    /// Every spec field is reachable by a flag on `agent create`, `agent update` and `run`.
    #[test]
    fn every_spec_field_is_a_flag_on_create_and_update() {
        let mut cli = crate::Cli::command();
        cli.build();
        let create = sub(&cli, &["agent", "create"]);
        let update = sub(&cli, &["agent", "update"]);
        let run = sub(&cli, &["run"]);
        for f in FIELDS {
            if f.path == "name" {
                // The positional NAME on create and run; `--name` renames on update.
                assert!(
                    create.get_positionals().any(|a| a.get_id() == "name"),
                    "create NAME"
                );
                assert!(
                    run.get_positionals().any(|a| a.get_id() == "name"),
                    "run NAME"
                );
                assert!(has_long(update, "name"), "update --name");
                continue;
            }
            for (cmd, which) in [(create, "create"), (update, "update"), (run, "run")] {
                let arg = cmd.get_arguments().find(|a| a.get_long() == Some(f.flag));
                let arg =
                    arg.unwrap_or_else(|| panic!("`{which}` has no --{} for {}", f.flag, f.path));
                if f.flag == spec::GLOBAL_FLAG {
                    // The global `--env`, which takes KEY=VALUE on these commands.
                    assert!(arg.is_global_set(), "--{} is the global flag", f.flag);
                    assert!(
                        arg.get_value_names()
                            .is_some_and(|v| v.iter().any(|n| n.contains("KEY=VALUE"))),
                        "--env takes KEY=VALUE"
                    );
                    assert!(
                        matches!(arg.get_action(), clap::ArgAction::Append),
                        "--env repeatable"
                    );
                    continue;
                }
                assert_eq!(
                    arg.get_help()
                        .map(|h| h.to_string().starts_with(f.description)),
                    Some(true),
                    "--{} help",
                    f.flag
                );
                if f.kind == FieldKind::Choice {
                    let got: Vec<String> = arg
                        .get_possible_values()
                        .iter()
                        .map(|p| p.get_name().to_string())
                        .collect();
                    assert_eq!(got, f.choices, "--{} choices", f.flag);
                }
                let many = matches!(arg.get_action(), clap::ArgAction::Append);
                assert_eq!(many, f.repeatable, "--{} repeatable", f.flag);
            }
            if f.repeatable {
                assert!(
                    has_long(update, &format!("{}-rm", f.flag)),
                    "update --{}-rm",
                    f.flag
                );
            }
        }
    }

    #[test]
    fn cli_is_well_formed() {
        crate::Cli::command().debug_assert();
    }

    #[test]
    fn every_new_command_has_an_example() {
        let cli = crate::Cli::command();
        let mut paths: Vec<Vec<&str>> = [
            "run",
            "stop",
            "restart",
            "cancel",
            "ps",
            "logs",
            "prompt",
            "exec",
            "attach",
            "decisions",
            "decide",
            "deny",
            "completions",
        ]
        .iter()
        .map(|c| vec![*c])
        .collect();
        for c in [
            "status",
            "logs",
            "restart",
            "doctor",
            "install",
            "uninstall",
            "report",
        ] {
            paths.push(vec!["daemon", c]);
        }
        for c in [
            "create",
            "update",
            "ls",
            "inspect",
            "rm",
            "join",
            "leave",
            "move",
            "trust-git",
        ] {
            paths.push(vec!["agent", c]);
        }
        for c in ["ls", "enable", "disable"] {
            paths.push(vec!["harness", c]);
        }
        for p in paths {
            let c = sub(&cli, &p);
            let after = c
                .get_after_help()
                .map(|h| h.to_string())
                .unwrap_or_default();
            assert!(after.contains("cortadis "), "{p:?} has no example");
        }
    }

    #[test]
    fn spec_flags_parse() {
        let cli = crate::Cli::try_parse_from([
            "cortadis",
            "agent",
            "update",
            "rev",
            "--cpus",
            "unset",
            "--room",
            "#a",
            "--room-rm",
            "#b",
            "--trust",
            "org=run",
            "--isolation",
            "vm",
            "--env",
            "A=1",
        ])
        .unwrap();
        let crate::Command::Agent {
            command: crate::AgentCommand::Local(AgentLocal::Update { agent, spec }),
        } = cli.command
        else {
            panic!("parsed something else")
        };
        assert_eq!(agent, "rev");
        assert_eq!(cli.env, vec![crate::EnvArg::Var("A=1".into())]);
        let p = spec
            .0
            .to_patch(Some(&cortadis_daemon_protocol::agent::AgentSpec::new(
                "rev", "codex", "/w",
            )))
            .unwrap();
        assert_eq!(p.limits.cpus, Some(0.0));
        assert_eq!(p.rooms, Some(vec!["#a".to_string()]));
        assert!(
            crate::Cli::try_parse_from([
                "cortadis",
                "agent",
                "update",
                "rev",
                "--isolation",
                "maybe"
            ])
            .is_err()
        );
        assert!(
            crate::Cli::try_parse_from(["cortadis", "agent", "update", "rev", "--memory", "lots"])
                .is_err()
        );
    }

    #[test]
    fn approve_and_deny_pick_the_right_option() {
        let d: Decision = serde_json::from_value(json!({
            "id": "dc_1", "agent": "a", "kind": "permission", "prompt": "p", "asked_at": 0,
            "options": [{"id": "allow_always", "label": "Always"}, {"id": "reject", "label": "No"}]
        }))
        .unwrap();
        assert_eq!(pick(Some(&d), true), "allow_always");
        assert_eq!(pick(Some(&d), false), "reject");
        assert_eq!(pick(None, true), "allow");
        // Claude Code's options: kinds as descriptions.
        let d: Decision = serde_json::from_value(json!({
            "id": "dec-3", "agent": "a", "kind": "permission", "prompt": "Allow Write hello.txt?", "asked_at": 0,
            "options": [
                {"id": "allow-with-updates", "label": "Yes, allow all edits", "description": "allow_always"},
                {"id": "allow-once", "label": "Yes", "description": "allow_once"},
                {"id": "reject", "label": "No", "description": "reject_once"}
            ]
        }))
        .unwrap();
        assert_eq!(pick(Some(&d), true), "allow-once");
        assert_eq!(pick(Some(&d), false), "reject");
        assert!(
            is_decision_id("dec-3")
                && is_decision_id("dc_01J8")
                && !is_decision_id("t_42")
                && !is_decision_id("dec-")
        );
    }

    #[test]
    fn completions_and_man_pages_generate() {
        for shell in [
            clap_complete::Shell::Bash,
            clap_complete::Shell::Zsh,
            clap_complete::Shell::Fish,
            clap_complete::Shell::PowerShell,
        ] {
            let mut buf = Vec::new();
            clap_complete::generate(
                shell,
                &mut crate::Cli::command(),
                cortadis_daemon_protocol::FLAVOR.cli_bin,
                &mut buf,
            );
            assert!(
                String::from_utf8_lossy(&buf).contains("decisions"),
                "{shell}"
            );
        }
        let dir = std::env::temp_dir().join(format!("cortadis-man-{}", std::process::id()));
        man(&dir).unwrap();
        let bin = cortadis_daemon_protocol::FLAVOR.cli_bin;
        assert!(dir.join(format!("{bin}.1")).exists());
        assert!(dir.join(format!("{bin}-agent-create.1")).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
