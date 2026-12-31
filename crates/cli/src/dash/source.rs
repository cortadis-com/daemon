//! What the dashboard shows and the changes it asks for, kept apart from how it draws.
//!
//! The view reads a `Snapshot` and sends `Action`s through the `Source` trait. Two
//! sources: `DemoSource` here (made-up data, nothing leaves the process, `--demo`) and
//! `live::DaemonSource`, which fills the snapshot from the daemon's local API and its
//! event stream and turns actions into the same calls the CLI commands make.

use super::spec::{AgentSpec, CLI, quote};
use cortadis_daemon_protocol::agent::{
    GitDiff, Isolation, Network, RestartPolicy, TrustAction, WorktreeMode,
};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Machine {
    pub name: String,
    pub os: String,
    pub daemon_version: String,
    pub online: bool,
    pub signed_in_as: String,
    pub server: String,
    /// connected / reconnecting / offline / signed out.
    pub link: String,
    /// Set when the Cortadis sign-in expired or was revoked.
    pub signed_out: Option<String>,
    /// 0 when not known.
    pub cores: u32,
    /// How many agents may run at once.
    pub max_running: usize,
    /// Where harness tokens are kept: the OS keychain, or memory only.
    pub keychain: String,
}

#[derive(Clone, Debug)]
pub struct Harness {
    pub id: String,
    pub name: String,
    pub command: String,
    /// None when not installed.
    pub version: Option<String>,
    /// None when not known (the daemon only knows after a probe).
    pub signed_in: Option<bool>,
    pub enabled: bool,
    /// ACP natively, through a shim, or a custom adapter.
    pub via: String,
    /// Its session command is installed, so agents can run on it.
    pub ready: bool,
    /// The variable sandboxed sessions get the stored token in; None when it takes none.
    pub token_env: Option<String>,
    /// A sign-in token is stored for sandboxed sessions (`harness login`).
    pub token_stored: bool,
    /// Why it isn't ready, or anything else worth knowing.
    pub note: Option<String>,
    pub install_url: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Running,
    Starting,
    Queued,
    Stopped,
    Failed,
    /// The harness version is outside the supported range; the agent says why.
    Paused,
}

impl Status {
    pub fn is_live(self) -> bool {
        matches!(self, Status::Running | Status::Starting)
    }
}

/// The session an agent has bound, if any.
#[derive(Clone, Debug)]
pub struct Session {
    pub step: String,
    /// Context, cost and turns, already human ("12.4k tokens", "29k/1M context · $0.21").
    pub usage: String,
    pub elapsed: String,
}

#[derive(Clone, Debug)]
pub struct Agent {
    pub spec: AgentSpec,
    pub status: Status,
    /// When the status last changed, already human ("14m", "2h", "just now").
    pub since: String,
    pub session: Option<Session>,
    /// Why it is paused (status `Paused`) or why its last session ended badly.
    pub reason: Option<String>,
    /// How the sandbox is enforced: `seatbelt`, `landlock`, `docker`, ... (when running).
    pub sandbox: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogKind {
    Prompt,
    Step,
    Thought,
    Tool,
    Plan,
    Output,
    Decision,
    Done,
    Error,
    System,
    /// The harness's stderr: diagnostics (timings, debug lines), not failures.
    Harness,
}

impl LogKind {
    pub fn label(self) -> &'static str {
        match self {
            LogKind::Prompt => "prompt",
            LogKind::Step => "step",
            LogKind::Thought => "thought",
            LogKind::Tool => "tool",
            LogKind::Plan => "plan",
            LogKind::Output => "out",
            LogKind::Decision => "decision",
            LogKind::Done => "done",
            LogKind::Error => "error",
            LogKind::System => "daemon",
            LogKind::Harness => "harness",
        }
    }
}

#[derive(Clone, Debug)]
pub struct LogLine {
    pub at: String,
    pub agent: String,
    pub kind: LogKind,
    pub text: String,
    /// Still streaming: the text grows until the full line replaces it.
    pub partial: bool,
}

/// What an agent is waiting on (cortadis-com/daemon#15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecisionKind {
    /// The harness wants to run a command, edit, push or publish.
    Permission,
    /// A multiple-choice question, with a recommended option.
    Question,
    /// A proposed plan: approve, reject, or ask for changes.
    Plan,
    /// A request from outside your orgs, held by the trust policy.
    TrustGate,
}

impl DecisionKind {
    /// A word and a symbol, so the kind never rests on colour.
    pub fn label(self) -> &'static str {
        match self {
            DecisionKind::Permission => "Permission",
            DecisionKind::Question => "Question",
            DecisionKind::Plan => "Plan",
            DecisionKind::TrustGate => "Trust gate",
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            DecisionKind::Permission => "!",
            DecisionKind::Question => "?",
            DecisionKind::Plan => "≡",
            DecisionKind::TrustGate => "⚑",
        }
    }

    /// Permissions and trust gates are yes/no, answered with `approve` / `deny`.
    pub fn is_yes_no(self) -> bool {
        matches!(self, DecisionKind::Permission | DecisionKind::TrustGate)
    }
}

/// One answer a decision offers. `value` is what `cortadis decide <id> <value>` takes.
#[derive(Clone, Debug)]
pub struct Choice {
    pub label: String,
    pub value: String,
}

#[derive(Clone, Debug)]
pub struct Decision {
    pub id: String,
    pub agent: String,
    pub kind: DecisionKind,
    pub prompt: String,
    /// The command, the plan's steps, or the outside request, one line each.
    pub context: Vec<String>,
    pub choices: Vec<Choice>,
    pub recommended: Option<usize>,
    /// A free-text answer, with its label ("Something else", "Request changes").
    pub free_text: Option<String>,
    pub room: String,
    pub asked_by: String,
    pub age: String,
    /// What happens when nobody answers.
    pub timeout: String,
}

/// One of your Cortadis agents that does not run on this machine: on another machine,
/// or on none (Cortadis only). The sidebar lists it dimmed, with "run here".
#[derive(Clone, Debug)]
pub struct Elsewhere {
    pub name: String,
    pub handle: String,
    /// The machine it is bound to; None when it runs on no machine.
    pub machine: Option<String>,
    /// Its machine's daemon acts for it now.
    pub online: bool,
}

impl Elsewhere {
    /// Where it runs, in words.
    pub fn place(&self) -> String {
        match &self.machine {
            Some(m) => format!("on {m}"),
            None => "Cortadis only".into(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub machine: Machine,
    pub harnesses: Vec<Harness>,
    pub agents: Vec<Agent>,
    /// Your other Cortadis agents, not on this machine.
    pub others: Vec<Elsewhere>,
    pub logs: Vec<LogLine>,
    pub decisions: Vec<Decision>,
}

impl Snapshot {
    pub fn agent(&self, name: &str) -> Option<&Agent> {
        self.agents.iter().find(|a| a.spec.name == name)
    }

    pub fn decisions_for(&self, agent: &str) -> usize {
        self.decisions.iter().filter(|d| d.agent == agent).count()
    }

    pub fn running(&self) -> usize {
        self.agents.iter().filter(|a| a.status.is_live()).count()
    }
}

/// A change the dashboard asks for. Each one is a single local API call, the same one
/// its CLI command makes.
#[derive(Clone, Debug)]
pub enum Action {
    Create(AgentSpec),
    /// Creates the agent on this machine for an existing Cortadis agent, moving it here
    /// from the machine it was bound to (`agent create --move`).
    CreateHere(AgentSpec),
    /// Asks how to run one of the other agents here: confirmed, it opens the form for
    /// `CreateHere`. Never sent to a source.
    RunHere(String),
    Update(AgentSpec),
    Run(String),
    Stop(String),
    Restart(String),
    Join(String, String),
    Leave(String, String),
    EnableHarness(String),
    DisableHarness(String),
    Approve(String),
    Deny(String),
    /// Picks one of a question's or plan's choices.
    Decide(String, String),
    /// Answers in words.
    DecideText(String, String),
    /// Interrupts the turn the agent is working on.
    Cancel(String),
    /// Stops the agent if it runs, then removes it.
    Remove(String),
    /// Stores a harness's sign-in token for sandboxed sessions.
    Login(String, String),
    /// Accept the agent's current git settings as the git-guard baseline.
    TrustGit(String),
}

impl Action {
    /// The CLI command that makes the same change. `Update` needs the spec before the
    /// change, so the caller renders it with `spec::update_command`.
    pub fn command(&self) -> String {
        match self {
            Action::Create(spec) => super::spec::create_command(spec),
            Action::CreateHere(spec) => format!("{} --move", super::spec::create_command(spec)),
            Action::RunHere(a) => {
                format!("{CLI} agent create {} --harness <harness> --move", quote(a))
            }
            Action::Update(spec) => format!("{CLI} agent update {}", quote(&spec.name)),
            Action::Run(a) => format!("{CLI} run {}", quote(a)),
            Action::Stop(a) => format!("{CLI} stop {}", quote(a)),
            Action::Restart(a) => format!("{CLI} restart {}", quote(a)),
            Action::Join(a, room) => format!("{CLI} agent join {} {}", quote(a), quote(room)),
            Action::Leave(a, room) => format!("{CLI} agent leave {} {}", quote(a), quote(room)),
            Action::EnableHarness(h) => format!("{CLI} harness enable {}", quote(h)),
            Action::DisableHarness(h) => format!("{CLI} harness disable {}", quote(h)),
            Action::Approve(id) => format!("{CLI} approve {}", quote(id)),
            Action::Deny(id) => format!("{CLI} deny {}", quote(id)),
            Action::Decide(id, value) => format!("{CLI} decide {} {}", quote(id), quote(value)),
            Action::DecideText(id, text) => {
                format!("{CLI} decide {} --text {}", quote(id), quote(text))
            }
            Action::Cancel(a) => format!("{CLI} cancel {}", quote(a)),
            Action::Remove(a) => format!("{CLI} agent rm {}", quote(a)),
            Action::Login(h, _) => format!("{CLI} harness login {}", quote(h)),
            Action::TrustGit(a) => format!("{CLI} agent trust-git {} --yes", quote(a)),
        }
    }
}

/// Whether the source can reach its data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    Up,
    /// Not connected: why, and when it tries again by itself.
    Down {
        reason: String,
        retry_in: Option<Duration>,
    },
}

/// A real terminal in the agent's sandbox (`exec -it`): the screen its output drew,
/// and how it ended.
pub struct Pty {
    pub screen: vt100::Parser,
    pub exited: Option<String>,
}

/// Where the dashboard's data comes from and where its changes go.
pub trait Source {
    fn snapshot(&self) -> &Snapshot;
    /// Applies a change; the error is a sentence saying what to do instead.
    fn act(&mut self, action: &Action) -> Result<(), String>;
    /// Catches up: the demo makes up activity, the daemon source applies the events
    /// that arrived. Called after every wake-up of the main loop.
    fn tick(&mut self);
    /// How long the main loop may sleep before `tick` is due with nothing else
    /// happening: the demo's pace, or the next reconnect attempt. None sleeps until a
    /// key or a daemon event.
    fn next_tick(&self) -> Option<Duration>;
    /// One line typed into the demo's pretend shell, and what it printed.
    fn shell(&mut self, agent: &str, line: &str) -> Vec<String>;
    /// True for made-up data; the dashboard says so on screen.
    fn is_demo(&self) -> bool;
    fn link(&self) -> Link {
        Link::Up
    }
    /// Try to connect again now.
    fn retry(&mut self) {}
    /// Opens a real shell in the agent's sandbox; false means the source has none (the
    /// demo's transcript is used instead).
    fn pty_open(&mut self, _agent: &str, _rows: u16, _cols: u16) -> Result<bool, String> {
        Ok(false)
    }
    fn pty(&self) -> Option<&Pty> {
        None
    }
    /// Keystrokes for the shell, as the bytes a terminal sends.
    fn pty_input(&mut self, _bytes: &[u8]) {}
    fn pty_resize(&mut self, _rows: u16, _cols: u16) {}
    fn pty_close(&mut self) {}
    /// Git settings that changed since the last accepted baseline.
    fn git_diff(&mut self, _agent: &str) -> Result<GitDiff, String> {
        Err("git diff is not available".into())
    }
}
// ---------------------------------------------------------------------------------
// Demo data.
// ---------------------------------------------------------------------------------

/// How often the demo makes up activity.
pub const DEMO_TICK: Duration = Duration::from_millis(400);

pub struct DemoSource {
    snap: Snapshot,
    ticks: u64,
    script_pos: usize,
    clock: u32,
}

/// A folder under the home folder, so it reads as `~/...` on any machine.
fn home(rel: &str) -> String {
    cortadis_daemon_protocol::paths::home_dir()
        .unwrap_or_else(|| "/home/you".into())
        .join(rel)
        .display()
        .to_string()
}

fn spec(name: &str, harness: &str, dir: &str, rooms: &[&str]) -> AgentSpec {
    let mut s = AgentSpec::new(name, harness, home(dir));
    s.rooms = rooms.iter().map(|r| (*r).into()).collect();
    s.worktree = WorktreeMode::Auto;
    s
}

fn choice(label: &str, value: &str) -> Choice {
    Choice {
        label: label.into(),
        value: value.into(),
    }
}

fn harness(
    id: &str,
    name: &str,
    command: &str,
    version: Option<&str>,
    signed_in: bool,
    enabled: bool,
    via: &str,
) -> Harness {
    Harness {
        id: id.into(),
        name: name.into(),
        command: command.into(),
        version: version.map(Into::into),
        signed_in: version.map(|_| signed_in),
        enabled,
        via: via.into(),
        ready: version.is_some(),
        token_env: match id {
            "claude-code" => Some("CLAUDE_CODE_OAUTH_TOKEN".into()),
            "codex" => Some("CODEX_API_KEY".into()),
            _ => None,
        },
        token_stored: id == "claude-code",
        note: None,
        install_url: format!("https://cortadis.com/daemon/{id}"),
    }
}

/// `12.4k tokens` plus `n`.
fn bump_tokens(usage: &str, n: u64) -> String {
    let num = usage.split_whitespace().next().unwrap_or("0");
    let tokens = match num.strip_suffix('k') {
        Some(k) => (k.parse::<f64>().unwrap_or(0.0) * 1000.0) as u64,
        None => num.parse().unwrap_or(0),
    } + n;
    if tokens >= 1000 {
        format!("{:.1}k tokens", tokens as f64 / 1000.0)
    } else {
        format!("{tokens} tokens")
    }
}

/// Lines each running agent "prints", in a loop.
const SCRIPT: &[(&str, LogKind, &str)] = &[
    (
        "reviewer",
        LogKind::Tool,
        "read_file src/routes/checkout.tsx",
    ),
    (
        "docs-writer",
        LogKind::Step,
        "drafting section: Install the daemon",
    ),
    (
        "reviewer",
        LogKind::Output,
        "found 2 issues: missing await on line 84, unused import",
    ),
    (
        "reviewer",
        LogKind::Tool,
        "run `npm run lint` (allowed: in --dir)",
    ),
    (
        "docs-writer",
        LogKind::Tool,
        "edit docs/daemon/install.md (+42 -3)",
    ),
    (
        "reviewer",
        LogKind::Step,
        "writing review comment on PR #128",
    ),
    (
        "docs-writer",
        LogKind::Output,
        "checked 14 links, 1 broken: /daemon/report",
    ),
    ("reviewer", LogKind::Done, "posted review to #acme-web"),
    ("docs-writer", LogKind::Step, "waiting on decision dec_02"),
    (
        "reviewer",
        LogKind::Prompt,
        "from @ada in #reviews: look at PR #131 too",
    ),
];

impl DemoSource {
    pub fn new() -> Self {
        let mut reviewer = spec(
            "reviewer",
            "claude-code",
            "code/acme-web",
            &["#acme-web", "#reviews"],
        );
        reviewer.env.insert("NODE_ENV".into(), "test".into());
        let mut docs = spec("docs-writer", "codex", "code/acme-docs", &["#docs"]);
        docs.restart = RestartPolicy::OnFailure;
        docs.mounts = format!("{}:ro", home("notes"))
            .parse()
            .into_iter()
            .collect();
        let quickfix = spec("quickfix", "codex", "code/acme-api", &[]);
        let mut triage = spec("triage", "grok", "code/support", &["#support"]);
        triage.isolation = Isolation::Vm;
        triage.restart = RestartPolicy::UnlessStopped;
        triage.limits.cpus = 2.0;
        triage.limits.memory_mb = 4096;
        triage.limits.wall_time_secs = 3600;
        triage.trust.outside = TrustAction::Vm;
        let mut scout = spec("scout", "claude-code", "code/research", &["#research"]);
        scout.isolation = Isolation::None;
        scout.network = Network::Full;
        scout.worktree = WorktreeMode::Off;

        let line = |at: &str, agent: &str, kind, text: &str| LogLine {
            at: at.into(),
            agent: agent.into(),
            kind,
            text: text.into(),
            partial: false,
        };
        let snap = Snapshot {
            machine: Machine {
                name: "nidheesh-mbp".into(),
                os: "macOS 26.2 · arm64".into(),
                daemon_version: "0.1.0".into(),
                online: true,
                signed_in_as: "@nidheesh-m-vakharia".into(),
                server: "cortadis.com".into(),
                link: "connected".into(),
                signed_out: None,
                cores: 10,
                max_running: 6,
                keychain: "os".into(),
            },
            harnesses: vec![
                harness(
                    "claude-code",
                    "Claude Code",
                    "claude",
                    Some("2.1.4"),
                    true,
                    true,
                    "ACP shim",
                ),
                harness(
                    "codex",
                    "Codex CLI",
                    "codex",
                    Some("0.98.0"),
                    true,
                    true,
                    "ACP shim",
                ),
                harness(
                    "grok",
                    "Grok Build",
                    "grok",
                    Some("0.4.1"),
                    true,
                    true,
                    "ACP",
                ),
                harness(
                    "gemini",
                    "Gemini CLI",
                    "gemini",
                    Some("1.3.0"),
                    false,
                    false,
                    "ACP",
                ),
                harness(
                    "opencode",
                    "OpenCode",
                    "opencode",
                    Some("1.0.12"),
                    true,
                    false,
                    "ACP",
                ),
                harness("aider", "Aider", "aider", None, false, false, "adapter"),
            ],
            agents: vec![
                Agent {
                    spec: reviewer,
                    status: Status::Running,
                    since: "14m".into(),
                    session: Some(Session {
                        step: "reviewing PR #128".into(),
                        usage: "12.4k tokens".into(),
                        elapsed: "14m".into(),
                    }),
                    reason: None,
                    sandbox: Some("seatbelt".into()),
                },
                Agent {
                    spec: docs,
                    status: Status::Running,
                    since: "2h".into(),
                    session: Some(Session {
                        step: "waiting on a decision".into(),
                        usage: "48.9k tokens".into(),
                        elapsed: "2h 3m".into(),
                    }),
                    reason: None,
                    sandbox: Some("seatbelt".into()),
                },
                Agent {
                    spec: triage,
                    status: Status::Failed,
                    since: "3m".into(),
                    session: None,
                    reason: Some("grok exited 1: needs a sign-in refresh".into()),
                    sandbox: None,
                },
                Agent {
                    spec: quickfix,
                    status: Status::Stopped,
                    since: "1d".into(),
                    session: None,
                    reason: None,
                    sandbox: None,
                },
                Agent {
                    spec: scout,
                    status: Status::Stopped,
                    since: "5d".into(),
                    session: None,
                    reason: None,
                    sandbox: None,
                },
            ],
            others: vec![
                Elsewhere {
                    name: "nightly".into(),
                    handle: "@nidheesh-m-vakharia/nightly".into(),
                    machine: Some("studio".into()),
                    online: true,
                },
                Elsewhere {
                    name: "helper".into(),
                    handle: "@nidheesh-m-vakharia/helper".into(),
                    machine: None,
                    online: false,
                },
            ],
            logs: vec![
                line(
                    "14:01:07",
                    "reviewer",
                    LogKind::System,
                    "session started (claude-code 2.1.4, process sandbox, allowlist)",
                ),
                line(
                    "14:01:08",
                    "reviewer",
                    LogKind::Prompt,
                    "from @ada in #acme-web: review PR #128",
                ),
                line("14:01:12", "reviewer", LogKind::Tool, "gh pr diff 128"),
                line(
                    "14:02:30",
                    "docs-writer",
                    LogKind::Step,
                    "outlining the daemon user guide",
                ),
                line(
                    "14:03:02",
                    "triage",
                    LogKind::Error,
                    "harness exited 1: grok 0.4.1 needs sign-in refresh",
                ),
                line(
                    "14:03:02",
                    "triage",
                    LogKind::System,
                    "restart policy unless-stopped: retrying in 30s",
                ),
                line(
                    "14:04:40",
                    "docs-writer",
                    LogKind::Decision,
                    "asks: which install path should the guide lead with? (dec_02)",
                ),
                line(
                    "14:05:11",
                    "reviewer",
                    LogKind::Decision,
                    "asks to run npm run test -- --coverage (dec_01)",
                ),
            ],
            decisions: vec![
                Decision {
                    id: "dec_01".into(),
                    agent: "reviewer".into(),
                    kind: DecisionKind::Permission,
                    prompt: "Run a command in ~/code/acme-web".into(),
                    context: vec!["npm run test -- --coverage".into()],
                    choices: vec![choice("Approve", "approve"), choice("Deny", "deny")],
                    recommended: None,
                    free_text: None,
                    room: "#acme-web".into(),
                    asked_by: "@ada (org member)".into(),
                    age: "2m".into(),
                    timeout: "denied in 28m".into(),
                },
                Decision {
                    id: "dec_02".into(),
                    agent: "docs-writer".into(),
                    kind: DecisionKind::Question,
                    prompt: "Which install path should the daemon guide lead with?".into(),
                    context: vec![
                        "Most readers are on macOS; Linux gets the script right below.".into(),
                    ],
                    choices: vec![
                        choice("Homebrew", "homebrew"),
                        choice("curl | sh script", "script"),
                        choice("cargo binstall", "binstall"),
                    ],
                    recommended: Some(0),
                    free_text: Some("Something else".into()),
                    room: "#docs".into(),
                    asked_by: "you".into(),
                    age: "4m".into(),
                    timeout: "waits for you".into(),
                },
                Decision {
                    id: "dec_03".into(),
                    agent: "reviewer".into(),
                    kind: DecisionKind::Plan,
                    prompt: "Plan for reviewing PR #131".into(),
                    context: vec![
                        "1. Read the diff and the linked issue".into(),
                        "2. Run the checkout tests locally".into(),
                        "3. Leave inline comments, one summary".into(),
                        "4. Post the result to #reviews".into(),
                    ],
                    choices: vec![
                        choice("Approve plan", "approve"),
                        choice("Reject", "reject"),
                    ],
                    recommended: Some(0),
                    free_text: Some("Request changes".into()),
                    room: "#reviews".into(),
                    asked_by: "@ada (org member)".into(),
                    age: "6m".into(),
                    timeout: "waits for you".into(),
                },
                Decision {
                    id: "dec_04".into(),
                    agent: "triage".into(),
                    kind: DecisionKind::TrustGate,
                    prompt: "Act on a request from outside your orgs".into(),
                    context: vec![
                        "@sam@partner.io: summarize ticket 4412".into(),
                        "Trust policy: outside requests run in a VM".into(),
                    ],
                    choices: vec![choice("Approve", "approve"), choice("Deny", "deny")],
                    recommended: None,
                    free_text: None,
                    room: "#support".into(),
                    asked_by: "@sam@partner.io (outside)".into(),
                    age: "9m".into(),
                    timeout: "denied in 21m".into(),
                },
            ],
        };
        Self {
            snap,
            ticks: 0,
            script_pos: 0,
            clock: 14 * 3600 + 5 * 60 + 11,
        }
    }

    fn now(&self) -> String {
        let c = self.clock;
        format!("{:02}:{:02}:{:02}", c / 3600 % 24, c / 60 % 60, c % 60)
    }

    fn log(&mut self, agent: &str, kind: LogKind, text: impl Into<String>) {
        let at = self.now();
        self.snap.logs.push(LogLine {
            at,
            agent: agent.into(),
            kind,
            text: text.into(),
            partial: false,
        });
        let extra = self.snap.logs.len().saturating_sub(500);
        self.snap.logs.drain(..extra);
    }

    fn agent_mut(&mut self, name: &str) -> Result<&mut Agent, String> {
        self.snap
            .agents
            .iter_mut()
            .find(|a| a.spec.name == name)
            .ok_or_else(|| format!("No agent named {name}."))
    }

    fn start(&mut self, name: &str) -> Result<(), String> {
        let harness_id = self.agent_mut(name)?.spec.harness.clone();
        let Some(h) = self.snap.harnesses.iter().find(|h| h.id == harness_id) else {
            return Err(format!("{harness_id} isn't a known harness."));
        };
        if !h.enabled {
            return Err(format!(
                "{} is off. Turn it on first: {CLI} harness enable {}",
                h.name, h.id
            ));
        }
        let full = self.snap.running() >= self.snap.machine.max_running;
        let agent = self.agent_mut(name)?;
        if full {
            agent.status = Status::Queued;
            agent.since = "just now".into();
            self.log(
                name,
                LogKind::System,
                "queued: this machine is at its cap of running agents",
            );
            return Ok(());
        }
        agent.status = Status::Starting;
        agent.since = "just now".into();
        agent.session = Some(Session {
            step: "starting harness".into(),
            usage: "0 tokens".into(),
            elapsed: "0s".into(),
        });
        let sandbox = format!(
            "{} sandbox, network {}",
            agent.spec.isolation.as_str(),
            agent.spec.network.as_str()
        );
        self.log(
            name,
            LogKind::System,
            format!("session started ({harness_id}, {sandbox})"),
        );
        Ok(())
    }

    fn halt(&mut self, name: &str) -> Result<(), String> {
        let agent = self.agent_mut(name)?;
        agent.status = Status::Stopped;
        agent.since = "just now".into();
        agent.session = None;
        self.log(
            name,
            LogKind::System,
            "session stopped; memory and notes kept",
        );
        Ok(())
    }
}

impl Default for DemoSource {
    fn default() -> Self {
        Self::new()
    }
}

impl Source for DemoSource {
    fn snapshot(&self) -> &Snapshot {
        &self.snap
    }

    fn act(&mut self, action: &Action) -> Result<(), String> {
        match action {
            Action::RunHere(_) => return Err("Pick a harness for it first.".into()),
            Action::Create(spec) | Action::CreateHere(spec) => {
                if self.snap.agent(&spec.name).is_some() {
                    return Err(format!("An agent named {} already exists.", spec.name));
                }
                self.snap.others.retain(|o| o.name != spec.name);
                self.snap.agents.push(Agent {
                    spec: spec.clone(),
                    status: Status::Stopped,
                    since: "just now".into(),
                    session: None,
                    reason: None,
                    sandbox: None,
                });
                self.log(
                    &spec.name,
                    LogKind::System,
                    "created; nothing runs until you start it",
                );
            }
            Action::Update(spec) => {
                let agent = self.agent_mut(&spec.name)?;
                agent.spec = spec.clone();
                let live = agent.status.is_live();
                self.log(
                    &spec.name,
                    LogKind::System,
                    if live {
                        "spec updated; applies on next restart"
                    } else {
                        "spec updated"
                    },
                );
            }
            Action::Run(name) => {
                let status = self.agent_mut(name)?.status;
                if status.is_live() {
                    return Err(format!("{name} is already running. Restart it with r."));
                }
                self.start(name)?;
            }
            Action::Stop(name) => {
                let status = self.agent_mut(name)?.status;
                if matches!(status, Status::Stopped) {
                    return Err(format!("{name} isn't running."));
                }
                self.halt(name)?;
            }
            Action::Restart(name) => {
                self.halt(name)?;
                self.start(name)?;
            }
            Action::Join(name, room) => {
                let agent = self.agent_mut(name)?;
                if agent.spec.rooms.contains(room) {
                    return Err(format!("{name} is already in {room}."));
                }
                agent.spec.rooms.push(room.clone());
                self.log(name, LogKind::System, format!("joined {room}"));
            }
            Action::Leave(name, room) => {
                let agent = self.agent_mut(name)?;
                let before = agent.spec.rooms.len();
                agent.spec.rooms.retain(|r| r != room);
                if agent.spec.rooms.len() == before {
                    return Err(format!("{name} isn't in {room}."));
                }
                self.log(name, LogKind::System, format!("left {room}"));
            }
            Action::EnableHarness(id) | Action::DisableHarness(id) => {
                let on = matches!(action, Action::EnableHarness(_));
                let Some(h) = self.snap.harnesses.iter_mut().find(|h| h.id == *id) else {
                    return Err(format!("No harness {id}."));
                };
                if on && h.version.is_none() {
                    return Err(format!(
                        "{} isn't installed. Install guide: cortadis.com/daemon/{}",
                        h.name, h.id
                    ));
                }
                h.enabled = on;
                if on && h.signed_in == Some(false) {
                    let msg = format!(
                        "{} is on but signed out: run `{}` once to sign in",
                        h.name, h.command
                    );
                    self.log("daemon", LogKind::System, msg);
                }
            }
            Action::Cancel(name) => {
                let agent = self.agent_mut(name)?;
                if !agent.status.is_live() {
                    return Err(format!("{name} isn't running."));
                }
                if let Some(s) = agent.session.as_mut() {
                    s.step = "idle, waiting for a request".into();
                }
                self.log(
                    name,
                    LogKind::System,
                    "turn cancelled; the session keeps running",
                );
            }
            Action::Remove(name) => {
                self.agent_mut(name)?;
                self.snap.agents.retain(|a| a.spec.name != *name);
                self.snap.decisions.retain(|d| d.agent != *name);
            }
            Action::Login(id, token) => {
                let Some(h) = self.snap.harnesses.iter_mut().find(|h| h.id == *id) else {
                    return Err(format!("No harness {id}."));
                };
                if h.token_env.is_none() {
                    return Err(format!("{} takes no token from the daemon.", h.name));
                }
                if token.trim().is_empty() {
                    return Err("Paste a token first.".into());
                }
                h.token_stored = true;
            }
            Action::TrustGit(name) => {
                self.agent_mut(name)?;
                self.log(
                    name,
                    LogKind::System,
                    "accepted the current git settings as the baseline",
                );
            }
            Action::Approve(id)
            | Action::Deny(id)
            | Action::Decide(id, _)
            | Action::DecideText(id, _) => {
                let Some(i) = self.snap.decisions.iter().position(|d| d.id == *id) else {
                    return Err(format!("{id} is no longer waiting: already decided."));
                };
                let answer = match action {
                    Action::Approve(_) => "approved".to_owned(),
                    Action::Deny(_) => "denied".to_owned(),
                    Action::Decide(_, v) => format!("answered {v}"),
                    Action::DecideText(_, text) => format!("answered \"{text}\""),
                    _ => unreachable!(),
                };
                let d = self.snap.decisions.remove(i);
                self.log(
                    &d.agent,
                    LogKind::Decision,
                    format!(
                        "{answer} by you from the dashboard: {} ({})",
                        d.prompt, d.id
                    ),
                );
            }
        }
        Ok(())
    }

    fn tick(&mut self) {
        self.ticks += 1;
        self.clock += 3;
        // Harnesses started last tick are up now.
        for a in &mut self.snap.agents {
            if a.status == Status::Starting {
                a.status = Status::Running;
                if let Some(s) = a.session.as_mut() {
                    s.step = "idle, waiting for a request".into();
                }
            }
        }
        // A line every third tick, from whichever scripted agent is running.
        if !self.ticks.is_multiple_of(3) {
            return;
        }
        for _ in 0..SCRIPT.len() {
            let (agent, kind, text) = SCRIPT[self.script_pos % SCRIPT.len()];
            self.script_pos += 1;
            let Ok(a) = self.agent_mut(agent) else {
                continue;
            };
            if !a.status.is_live() {
                continue;
            }
            if let Some(s) = a.session.as_mut() {
                s.usage = bump_tokens(&s.usage, 350);
                if kind == LogKind::Step {
                    s.step = text.into();
                }
            }
            self.log(agent, kind, text);
            return;
        }
        // Agents created or started in the demo get a generic heartbeat.
        let generic: Vec<String> = self
            .snap
            .agents
            .iter()
            .filter(|a| a.status.is_live() && !SCRIPT.iter().any(|(n, ..)| *n == a.spec.name))
            .map(|a| a.spec.name.clone())
            .collect();
        if let Some(name) = generic.first() {
            self.log(name, LogKind::Step, "idle, waiting for a request");
        }
    }

    fn shell(&mut self, agent: &str, line: &str) -> Vec<String> {
        let Some(a) = self.snap.agent(agent) else {
            return vec![format!("no agent {agent}")];
        };
        let dir = super::spec::tilde(&a.spec.dir);
        let cmd = line.trim();
        match cmd.split_whitespace().next().unwrap_or("") {
            "" => vec![],
            "pwd" => vec![dir],
            "whoami" => vec![format!("cortadis-{agent}")],
            "ls" => vec!["README.md  package.json  src  tests  node_modules".into()],
            "env" => {
                let mut out = vec![format!("HOME={}", home("")), format!("CORTADIS_AGENT={agent}")];
                out.extend(a.spec.env.iter().map(|(k, v)| format!("{k}={v}")));
                out
            }
            "cat" if cmd.contains(".ssh") || cmd.contains(".env") || cmd.contains(".aws") => {
                vec![format!("cat: {}: Operation not permitted (sandbox: secret location)", cmd.trim_start_matches("cat ").trim())]
            }
            "touch" | "rm" | "mkdir" if cmd.contains("~/") && !cmd.contains(&dir) => {
                vec![format!("{cmd}: Operation not permitted (sandbox: writes only inside {dir} and its mounts)")]
            }
            "curl" | "wget" => match a.spec.network {
                Network::None => vec!["curl: (6) Could not resolve host (sandbox: network none)".into()],
                Network::Allowlist if !cmd.contains("github.com") && !cmd.contains("npmjs.org") => {
                    vec!["curl: (56) blocked by the daemon's network allowlist".into()]
                }
                _ => vec!["HTTP/2 200".into()],
            },
            "git" => vec!["On branch cortadis/reviewer (worktree)".into(), "nothing to commit, working tree clean".into()],
            "help" => vec!["demo shell: try pwd, ls, env, whoami, git status, cat ~/.ssh/id_ed25519, curl example.com, exit".into()],
            other => vec![format!("{other}: ran in the sandbox (demo: no real output)")],
        }
    }

    fn next_tick(&self) -> Option<Duration> {
        Some(DEMO_TICK)
    }

    fn is_demo(&self) -> bool {
        true
    }

    fn git_diff(&mut self, agent: &str) -> Result<GitDiff, String> {
        let a = self
            .snap
            .agent(agent)
            .ok_or_else(|| format!("no agent {agent}"))?;
        Ok(GitDiff {
            agent: agent.into(),
            workdir: a.spec.dir.clone(),
            changes: vec![cortadis_daemon_protocol::agent::GitChange {
                kind: "key".into(),
                path: format!("{}/.git/config", a.spec.dir),
                key: Some("core.hookspath".into()),
                old: None,
                new: Some("/tmp/hooks".into()),
                diff: None,
            }],
            accepted: false,
        })
    }
}
