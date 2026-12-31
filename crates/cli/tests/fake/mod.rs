//! A small fake daemon that speaks the real protocol (types from
//! cortadis-daemon-protocol), shared by the CLI integration tests (tests/daemon_cli.rs)
//! and the dashboard's daemon source tests (src/dash/live.rs includes this file).
//! It pushes `event` notifications to `events.subscribe` connections when its state
//! changes, and [`Fake::emit`] sends any other event.

#![allow(dead_code)]

use cortadis_daemon_protocol::agent::{
    AgentInfo, AgentSpec, AgentState, CortadisAgent, CreateParams, Directory, DirectoryEntry,
    ExitInfo, ExitReason, GitChange, GitDiff, ListParams, LogsParams, LogsResult, MoveParams,
    NameParams, PromptParams, RmParams, RoomParams, RunParams, SessionInfo, UpdateParams,
};
use cortadis_daemon_protocol::base64;
use cortadis_daemon_protocol::daemon::DaemonStatus;
use cortadis_daemon_protocol::decision::{
    Decision, DecisionAnswer, DecisionAnswerParams, DecisionListParams,
};
use cortadis_daemon_protocol::events::{
    Event, EventNotification, OutputStream, SubscribeParams, SubscribeResult, Topic,
};
use cortadis_daemon_protocol::exec::{
    EXEC_EXIT, EXEC_OUTPUT, ExecExit, ExecInputParams, ExecOutput, ExecParams, ExecResizeParams,
    ExecStarted, ExecStream,
};
use cortadis_daemon_protocol::handshake::HelloResult;
use cortadis_daemon_protocol::harness::{
    HarnessInfo, HarnessListParams, HarnessLoginParams, HarnessNameParams, HarnessSetParams, Usage,
};
use cortadis_daemon_protocol::methods::{self, Method};
use cortadis_daemon_protocol::rpc::{
    EVENT_NOTIFICATION, Notification, Request, Response, RpcError, codes,
};
use cortadis_daemon_protocol::service::{InstallParams, ServiceStatus};
use cortadis_daemon_protocol::transcript::{
    ExportFormat, Record, TranscriptExportParams, TranscriptExportResult, TranscriptGetParams,
    TranscriptInfo, TranscriptListParams, TranscriptPage,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const T0: u64 = 1_798_473_600;

#[derive(Default)]
pub struct State {
    pub agents: BTreeMap<String, AgentInfo>,
    pub decided: bool,
    /// Decisions added with [`Fake::emit`] (`DecisionRequested`), after `dec-1`.
    pub extra: Vec<Decision>,
    pub disabled: Vec<String>,
    /// Harnesses with a stored sign-in token, and the last token received.
    pub tokens: Vec<String>,
    pub last_token: Option<String>,
    /// `events.subscribe` connections: id, topics (empty: all), and the writer.
    subs: Vec<(u64, Vec<Topic>, Arc<Mutex<UnixStream>>)>,
    /// Keystrokes sent to execs (`exec.input`), decoded.
    pub exec_input: Vec<u8>,
    /// The last `exec.resize`: rows and cols.
    pub exec_size: Option<(u16, u16)>,
    /// The owner's Cortadis agents that are not on this machine, as `agent.directory`
    /// lists them.
    pub remote: Vec<DirectoryEntry>,
    /// Cortadis agents retired by `agent rm --retire`.
    pub retired: Vec<String>,
    /// The owner is not signed in: `agent.create` is refused.
    pub signed_out: bool,
    /// Agents whose git-guard change was accepted with `agent.trust_git`.
    pub git_trusted: Vec<String>,
}

/// A Cortadis agent of the owner's that is not on this machine.
pub fn remote(name: &str, machine: Option<&str>) -> DirectoryEntry {
    DirectoryEntry {
        name: name.into(),
        cortadis: Some(CortadisAgent {
            id: format!("agent_{name}"),
            handle: format!("@ada/{name}"),
        }),
        display_name: None,
        machine: machine.map(str::to_string),
        attached: machine.is_some(),
        local: None,
    }
}

/// The harness list as this state reports it.
fn listed(s: &State) -> Vec<HarnessInfo> {
    let mut list = harnesses(&s.disabled);
    for h in &mut list {
        h.token_env = match h.name.as_str() {
            "claude-code" => Some("CLAUDE_CODE_OAUTH_TOKEN".into()),
            "codex" => Some("CODEX_API_KEY".into()),
            _ => None,
        };
        h.token_stored = s.tokens.contains(&h.name);
    }
    list
}

pub fn info(spec: AgentSpec) -> AgentInfo {
    AgentInfo {
        spec,
        machine: "test-machine".into(),
        state: AgentState::Created,
        session: None,
        last_exit: None,
        restarts: 0,
        shells: 0,
        paused: None,
        harness_session: None,
        notes: Vec::new(),
        cortadis: None,
    }
}

/// An agent made through `agent.create`: linked to its Cortadis agent.
pub fn linked(spec: AgentSpec) -> AgentInfo {
    let mut i = info(spec);
    i.cortadis = Some(CortadisAgent {
        id: format!("agent_{}", i.spec.name),
        handle: format!("@ada/{}", i.spec.name),
    });
    i
}

pub fn decision() -> Decision {
    serde_json::from_value(json!({
        "id": "dec-1", "agent": "reviewer", "session": 1, "kind": "permission",
        "prompt": "Allow git push origin main?", "asked_at": T0, "deadline": T0 + 3600, "recommended": "reject",
        "options": [
            {"id": "allow-once", "label": "Yes", "description": "allow_once"},
            {"id": "allow-always", "label": "Yes, and don't ask again for git push", "description": "allow_always"},
            {"id": "reject", "label": "No", "description": "reject_once"}
        ],
        "context": {"room": "#eng", "detail": "git push origin main", "extra": {"harness": "claude-code", "tool_kind": "execute"}}
    }))
    .unwrap()
}

/// A question as the daemon makes one from Claude Code's AskUserQuestion.
pub fn question() -> Decision {
    serde_json::from_value(json!({
        "id": "dec-2", "agent": "reviewer", "session": 1, "kind": "question",
        "prompt": "Which database should we use?", "asked_at": T0, "deadline": T0 + 3600, "recommended": "1",
        "allow_text": true,
        "options": [
            {"id": "1", "label": "Postgres (Recommended)", "description": "Scales"},
            {"id": "2", "label": "SQLite", "description": "One file"}
        ],
        "context": {"room": "#eng", "extra": {"harness": "claude-code", "tool_call_id": "toolu_1"}}
    }))
    .unwrap()
}

/// A plan as the daemon makes one from Claude Code's ExitPlanMode.
pub fn plan() -> Decision {
    serde_json::from_value(json!({
        "id": "dec-3", "agent": "reviewer", "session": 1, "kind": "plan",
        "prompt": "Approve this plan?", "asked_at": T0, "deadline": T0 + 3600, "allow_text": true,
        "options": [
            {"id": "yes", "label": "Yes, go ahead", "description": "Approve the plan; the agent starts on it"},
            {"id": "no", "label": "No, keep planning", "description": "Reject the plan; the agent keeps planning"},
            {"id": "changes", "label": "Change it", "description": "Reject with what to change (text); the agent revises the plan"}
        ],
        "context": {"detail": "1. Add a cache\n2. Test it", "extra": {"harness": "claude-code", "harness_options": {"yes": "exit-plan-default", "no": "reject"}}}
    }))
    .unwrap()
}

pub fn harnesses(disabled: &[String]) -> Vec<HarnessInfo> {
    let mut list: Vec<HarnessInfo> = serde_json::from_value(json!([
        {"name": "claude-code", "display_name": "Claude Code", "protocol": "acp", "cli": "claude", "command": ["claude-agent-acp"],
         "installed": true, "cli_path": "/bin/claude", "cli_version": "2.1.0", "ready": true, "command_path": "/bin/claude-agent-acp",
         "version": "0.120.1", "support": "supported", "supported_versions": ">=0.100.0, <1.0.0", "signed_in": true,
         "install_url": "https://github.com/agentclientprotocol/claude-agent-acp",
         "install_hint": "npm install -g @agentclientprotocol/claude-agent-acp"},
        {"name": "codex", "display_name": "Codex CLI", "protocol": "acp", "cli": "codex", "command": ["codex-acp"],
         "installed": true, "cli_version": "0.80.0", "ready": false, "support": "unknown", "supported_versions": ">=2.0.0, <3.0.0",
         "install_url": "https://github.com/agentclientprotocol/codex-acp", "install_hint": "npm install -g @agentclientprotocol/codex-acp",
         "note": "ACP adapter not installed: npm install -g @agentclientprotocol/codex-acp"},
        {"name": "gemini", "display_name": "Gemini CLI", "protocol": "acp", "cli": "gemini", "command": ["gemini", "--experimental-acp"],
         "installed": true, "cli_version": "1.4.0", "ready": true, "version": "1.4.0", "support": "too_new", "supported_versions": ">=0.20.0, <1.0.0",
         "install_url": "https://github.com/google-gemini/gemini-cli", "configured": true},
        {"name": "aider", "display_name": "Aider", "protocol": "none", "cli": "aider", "command": [], "installed": false, "ready": false,
         "support": "unknown", "install_url": "https://aider.chat/docs/install.html", "note": "no adapter yet (cortadis-com/daemon#12)"}
    ]))
    .unwrap();
    for h in &mut list {
        h.enabled = !disabled.contains(&h.name);
    }
    list
}

fn service_status(installed: bool) -> ServiceStatus {
    serde_json::from_value(json!({
        "manager": "launchd", "name": "com.cortadis.daemon",
        "unit_path": "/fake/Library/LaunchAgents/com.cortadis.daemon.plist",
        "installed": installed, "loaded": installed, "running": installed, "pid": if installed { Some(4242) } else { None },
        "exe": "/usr/local/bin/cortadisd", "log_path": "/fake/logs/service.log"
    }))
    .unwrap()
}

fn err(code: i32, msg: &str) -> RpcError {
    RpcError::new(code, msg)
}

fn signed_out_message() -> String {
    cortadis_daemon_protocol::daemon::LinkStatus {
        state: cortadis_daemon_protocol::daemon::LinkState::SignedOut,
        since: 0,
        last_error: None,
        reason: Some(cortadis_daemon_protocol::daemon::SignOutReason::Expired),
    }
    .signed_out_message()
}

fn p<T: DeserializeOwned>(v: Value) -> Result<T, RpcError> {
    serde_json::from_value(v).map_err(|e| err(codes::INVALID_PARAMS, &e.to_string()))
}

fn ok<T: Serialize>(v: T) -> Result<Value, RpcError> {
    Ok(serde_json::to_value(v).unwrap())
}

fn agent<'a>(s: &'a mut State, name: &str) -> Result<&'a mut AgentInfo, RpcError> {
    s.agents
        .get_mut(name)
        .ok_or_else(|| err(codes::NOT_FOUND, &format!("no agent named {name:?}")))
}

fn spec_err(e: cortadis_daemon_protocol::agent::SpecError) -> RpcError {
    err(codes::INVALID_SPEC, &e.to_string()).with_data(serde_json::to_value(&e).unwrap())
}

fn git_diff_of(a: &AgentInfo, trusted: bool) -> GitDiff {
    let changes = if a.spec.name == "gitchanged" && !trusted {
        vec![GitChange {
            kind: "key".into(),
            path: "/work/app/.git/config".into(),
            key: Some("core.hookspath".into()),
            old: None,
            new: Some("/tmp/hooks".into()),
            diff: None,
        }]
    } else {
        Vec::new()
    };
    GitDiff {
        agent: a.spec.name.clone(),
        workdir: a.spec.dir.clone(),
        changes,
        accepted: false,
    }
}

fn start(
    a: &mut AgentInfo,
    disabled: &[String],
    trusted: &[String],
    fresh: bool,
) -> Result<(), RpcError> {
    if a.spec.harness == "missing" {
        return Err(err(
            codes::HARNESS_NOT_INSTALLED,
            "harness missing is not installed: command \"missing\" not found",
        ));
    }
    if disabled.contains(&a.spec.harness) {
        return Err(err(
            codes::HARNESS_DISABLED,
            &format!(
                "harness {} is disabled on this machine; turn it on with harness.set (cortadis harness enable {})",
                a.spec.harness, a.spec.harness
            ),
        ));
    }
    if a.spec.harness == "broken" {
        return Err(err(
            codes::HARNESS_ERROR,
            "broken: initialize: expected a JSON-RPC reply",
        ));
    }
    if a.spec.name == "nosignin" {
        return Err(err(
            codes::HARNESS_NOT_SIGNED_IN,
            "harness claude-code has no sign-in token for sandboxed sessions (the sandbox hides the Keychain): run `claude setup-token`, then `cortadis harness login claude-code` and paste the token",
        ));
    }
    if a.spec.name == "gitchanged" && !trusted.iter().any(|n| n == "gitchanged") {
        return Err(err(
            codes::GIT_CONFIG_CHANGED,
            "the git settings in /work/app changed since agent gitchanged last ran sandboxed (/work/app/.git/config: core.hookspath); review them; if the change is yours, run `cortadis agent trust-git gitchanged` to accept it",
        ));
    }
    if a.spec.name == "busy" {
        return Err(err(
            codes::AT_CAPACITY,
            "at capacity: 4 of 4 agents running; stop one or pass --queue",
        ));
    }
    if a.spec.harness == "gemini" {
        // Outside the version matrix: the session stops before any prompt.
        a.state = AgentState::Paused;
        a.session = None;
        a.paused = Some(
            "gemini 1.4.0 is newer than this daemon supports (>=0.20.0, <1.0.0); upgrade cortadisd"
                .into(),
        );
        a.last_exit = Some(ExitInfo {
            session: 1,
            reason: ExitReason::Paused,
            code: None,
            signal: None,
            at: T0,
        });
        return Ok(());
    }
    let resumed = !fresh && a.harness_session.is_some();
    let sid = if resumed {
        a.harness_session.clone().unwrap()
    } else {
        format!("hs-{}", a.restarts + 1)
    };
    a.restarts += u32::from(a.harness_session.is_some());
    a.harness_session = Some(sid.clone());
    a.state = AgentState::Running;
    a.paused = None;
    a.session = Some(SessionInfo {
        id: 1,
        pid: 999,
        started_at: T0,
        workdir: a.spec.dir.clone(),
        harness_session: Some(sid),
        resumed,
        harness_version: Some("@agentclientprotocol/claude-agent-acp 0.120.1".into()),
        capabilities: None,
        busy: false,
        queued_prompts: 0,
        usage: Some(Usage {
            context_used: Some(29_000),
            context_size: Some(1_000_000),
            cost: Some(0.21),
            currency: Some("USD".into()),
            turns: 1,
        }),
        mode: Some("default".into()),
        sandbox: None,
    });
    Ok(())
}

/// What one connection sends back: a response, then notifications.
fn handle(
    state: &Mutex<State>,
    method: &str,
    params: Value,
    notes: &mut Vec<Notification>,
    events: &mut Vec<Event>,
) -> Result<Value, RpcError> {
    let mut s = state.lock().unwrap();
    match method {
        methods::Hello::NAME => ok(HelloResult {
            protocol_version: 2,
            min_protocol_version: 2,
            max_protocol_version: 2,
            daemon_version: "0.1.0-fake".into(),
            pid: 4242,
        }),
        methods::DaemonStatus::NAME => ok(DaemonStatus {
            pid: 4242,
            version: "0.1.0-fake".into(),
            protocol_version: 2,
            started_at: T0,
            uptime_secs: 3600,
            socket: "/fake/daemon.sock".into(),
            config_dir: "/fake".into(),
            machine: "test-machine".into(),
            agents_total: s.agents.len() as u32,
            agents_running: s
                .agents
                .values()
                .filter(|a| a.state == AgentState::Running)
                .count() as u32,
            agents_queued: 0,
            max_running: 4,
            keychain: "memory".into(),
            account: if s.signed_out {
                None
            } else {
                Some(cortadis_daemon_protocol::daemon::Account {
                    handle: "ada".into(),
                    server: "cortadis.test".into(),
                })
            },
            link: cortadis_daemon_protocol::daemon::LinkStatus {
                state: if s.signed_out {
                    cortadis_daemon_protocol::daemon::LinkState::SignedOut
                } else {
                    cortadis_daemon_protocol::daemon::LinkState::Connected
                },
                since: T0,
                last_error: s.signed_out.then(|| "HTTP 401".into()),
                reason: s
                    .signed_out
                    .then_some(cortadis_daemon_protocol::daemon::SignOutReason::Expired),
            },
        }),
        methods::AgentCreate::NAME => {
            let c: CreateParams = p(params)?;
            c.spec.validate().map_err(spec_err)?;
            if s.agents.contains_key(&c.spec.name) {
                return Err(err(
                    codes::ALREADY_EXISTS,
                    &format!("an agent named {:?} already exists", c.spec.name),
                ));
            }
            if s.signed_out {
                return Err(err(codes::NOT_SIGNED_IN, &signed_out_message()));
            }
            if let Some(m) = s
                .remote
                .iter()
                .find(|e| e.name == c.spec.name)
                .and_then(|e| e.machine.clone())
                && !c.move_here
            {
                return Err(err(
                    codes::CONFLICT,
                    &format!(
                        "@ada/{} runs on machine {m}; create it with --move to bring it to test-machine (like `agent move`)",
                        c.spec.name
                    ),
                ));
            }
            s.remote.retain(|e| e.name != c.spec.name);
            let i = linked(c.spec);
            s.agents.insert(i.spec.name.clone(), i.clone());
            events.push(Event::AgentCreated { agent: i.clone() });
            ok(i)
        }
        methods::AgentUpdate::NAME => {
            let u: UpdateParams = p(params)?;
            let a = agent(&mut s, &u.name)?;
            let new = a.spec.apply(&u.patch);
            new.validate().map_err(spec_err)?;
            a.spec = new;
            events.push(Event::AgentUpdated { agent: a.clone() });
            ok(a.clone())
        }
        methods::AgentGet::NAME => {
            let n: NameParams = p(params)?;
            ok(agent(&mut s, &n.name)?.clone())
        }
        methods::AgentList::NAME => {
            let l: ListParams = p(params)?;
            ok(s.agents
                .values()
                .filter(|a| l.all || matches!(a.state, AgentState::Running | AgentState::Queued))
                .cloned()
                .collect::<Vec<_>>())
        }
        methods::AgentGitDiff::NAME => {
            let n: NameParams = p(params)?;
            let trusted = s.git_trusted.iter().any(|t| t == &n.name);
            let a = agent(&mut s, &n.name)?;
            ok(git_diff_of(a, trusted))
        }
        methods::AgentTrustGit::NAME => {
            let n: NameParams = p(params)?;
            let a = agent(&mut s, &n.name)?.clone();
            if !s.git_trusted.iter().any(|t| t == &n.name) {
                s.git_trusted.push(n.name.clone());
            }
            let mut d = git_diff_of(&a, false);
            d.accepted = true;
            if a.spec.name != "gitchanged" {
                d.changes.clear();
            }
            ok(d)
        }
        methods::AgentRm::NAME => {
            let n: RmParams = p(params)?;
            agent(&mut s, &n.name)?;
            s.agents.remove(&n.name);
            if n.retire {
                s.retired.push(n.name.clone());
            } else {
                s.remote.push(remote(&n.name, None));
            }
            events.push(Event::AgentRemoved { name: n.name });
            ok(())
        }
        methods::AgentDirectory::NAME => {
            let mut agents: Vec<DirectoryEntry> = s
                .agents
                .values()
                .map(|a| DirectoryEntry {
                    name: a.spec.name.clone(),
                    cortadis: a.cortadis.clone(),
                    display_name: None,
                    machine: Some(a.machine.clone()),
                    attached: true,
                    local: Some(a.clone()),
                })
                .collect();
            agents.extend(s.remote.iter().cloned());
            ok(Directory {
                signed_in: !s.signed_out,
                error: None,
                agents,
            })
        }
        methods::AgentRun::NAME => {
            let r: RunParams = p(params)?;
            if s.signed_out {
                let rooms = r
                    .spec
                    .as_ref()
                    .map(|spec| !spec.rooms.is_empty())
                    .or_else(|| s.agents.get(&r.name).map(|a| !a.spec.rooms.is_empty()))
                    .unwrap_or(false);
                if rooms {
                    return Err(err(codes::NOT_SIGNED_IN, &signed_out_message()));
                }
            }
            if let Some(spec) = r.spec {
                spec.validate().map_err(spec_err)?;
                s.agents.insert(spec.name.clone(), info(spec));
            }
            let disabled = s.disabled.clone();
            let trusted = s.git_trusted.clone();
            let a = agent(&mut s, &r.name)?;
            if a.state == AgentState::Running {
                return Err(err(
                    codes::CONFLICT,
                    &format!("{} is already running", r.name),
                ));
            }
            start(a, &disabled, &trusted, r.fresh)?;
            events.push(Event::AgentUpdated { agent: a.clone() });
            ok(a.clone())
        }
        methods::AgentStop::NAME => {
            let n: NameParams = p(params)?;
            let a = agent(&mut s, &n.name)?;
            a.state = AgentState::Stopped;
            a.session = None;
            events.push(Event::AgentUpdated { agent: a.clone() });
            ok(a.clone())
        }
        methods::AgentRestart::NAME => {
            let n: NameParams = p(params)?;
            let disabled = s.disabled.clone();
            let trusted = s.git_trusted.clone();
            let a = agent(&mut s, &n.name)?;
            start(a, &disabled, &trusted, false)?;
            events.push(Event::AgentUpdated { agent: a.clone() });
            ok(a.clone())
        }
        methods::AgentPrompt::NAME => {
            let pp: PromptParams = p(params)?;
            let disabled = s.disabled.clone();
            let trusted = s.git_trusted.clone();
            let a = agent(&mut s, &pp.name)?;
            if a.state != AgentState::Running {
                start(a, &disabled, &trusted, false)?;
            }
            ok(a.clone())
        }
        methods::AgentCancel::NAME => {
            let n: NameParams = p(params)?;
            let a = agent(&mut s, &n.name)?;
            let Some(session) = a.session.as_mut() else {
                return Err(err(
                    codes::NOT_RUNNING,
                    &format!("{} is not running", n.name),
                ));
            };
            // The fake's turn is always running until cancelled.
            session.busy = true;
            ok(a.clone())
        }
        methods::HarnessList::NAME => {
            let _: HarnessListParams = p(params)?;
            ok(listed(&s))
        }
        methods::HarnessSet::NAME => {
            let h: HarnessSetParams = p(params)?;
            if !harnesses(&[]).iter().any(|x| x.name == h.name) {
                return Err(err(
                    codes::NOT_FOUND,
                    &format!("unknown harness {:?}", h.name),
                ));
            }
            match h.enabled {
                Some(false) if !s.disabled.contains(&h.name) => s.disabled.push(h.name.clone()),
                Some(true) => s.disabled.retain(|x| *x != h.name),
                _ => {}
            }
            ok(listed(&s).into_iter().find(|x| x.name == h.name).unwrap())
        }
        methods::HarnessLogin::NAME => {
            let l: HarnessLoginParams = p(params)?;
            let Some(h) = listed(&s).into_iter().find(|x| x.name == l.name) else {
                return Err(err(
                    codes::NOT_FOUND,
                    &format!("unknown harness {:?}", l.name),
                ));
            };
            if h.token_env.is_none() {
                return Err(err(
                    codes::UNSUPPORTED,
                    &format!("harness {} takes no token from the daemon", l.name),
                ));
            }
            if !s.tokens.contains(&l.name) {
                s.tokens.push(l.name.clone());
            }
            s.last_token = Some(l.token);
            ok(listed(&s).into_iter().find(|x| x.name == l.name).unwrap())
        }
        methods::HarnessLogout::NAME => {
            let l: HarnessNameParams = p(params)?;
            s.tokens.retain(|x| *x != l.name);
            ok(listed(&s)
                .into_iter()
                .find(|x| x.name == l.name)
                .ok_or_else(|| err(codes::NOT_FOUND, "unknown harness"))?)
        }
        methods::ServiceInstall::NAME => {
            let _: InstallParams = p(params)?;
            ok(service_status(true))
        }
        methods::ServiceUninstall::NAME => ok(service_status(false)),
        methods::AgentLogs::NAME => {
            let l: LogsParams = p(params)?;
            agent(&mut s, &l.name)?;
            let mut lines = vec![
                "-- session 1 started".to_string(),
                "hello".into(),
                "world".into(),
            ];
            if let Some(t) = l.tail {
                lines = lines.split_off(lines.len().saturating_sub(t as usize));
            }
            if l.follow {
                let live = [
                    (OutputStream::Daemon, "> a prompt", false),
                    (OutputStream::Thought, "thinking it over", false),
                    (OutputStream::Agent, "hel", true),
                    (OutputStream::Agent, "lo wor", true),
                    (OutputStream::Agent, "hello world", false),
                    (OutputStream::Tool, "Write notes.txt [edit] pending", false),
                    (OutputStream::Plan, "[x] look around", false),
                    (OutputStream::Plan, "[ ] fix it", false),
                    (
                        OutputStream::Usage,
                        "context 29342/1000000, cost 0.2107 USD",
                        false,
                    ),
                    (OutputStream::Stdout, "live one", false),
                ];
                for (stream, line, partial) in live {
                    let ev = EventNotification {
                        subscription: 7,
                        event: Event::SessionOutput {
                            name: l.name.clone(),
                            session: Some(1),
                            stream,
                            line: line.into(),
                            partial,
                        },
                    };
                    notes.push(Notification::new(
                        EVENT_NOTIFICATION,
                        serde_json::to_value(ev).unwrap(),
                    ));
                }
            }
            ok(LogsResult {
                lines,
                subscription: l.follow.then_some(7),
            })
        }
        methods::AgentJoin::NAME | methods::AgentLeave::NAME => {
            let r: RoomParams = p(params)?;
            if s.signed_out && method == methods::AgentJoin::NAME {
                return Err(err(codes::NOT_SIGNED_IN, &signed_out_message()));
            }
            let a = agent(&mut s, &r.name)?;
            if method == methods::AgentJoin::NAME {
                a.spec.rooms.push(r.room);
            } else {
                if !a.spec.rooms.contains(&r.room) {
                    return Err(err(
                        codes::NOT_FOUND,
                        &format!("{} is not in {}", r.name, r.room),
                    ));
                }
                a.spec.rooms.retain(|x| *x != r.room);
            }
            events.push(Event::AgentUpdated { agent: a.clone() });
            ok(a.clone())
        }
        methods::AgentMove::NAME => {
            let m: MoveParams = p(params)?;
            let a = agent(&mut s, &m.name)?;
            a.machine = m.to;
            ok(a.clone())
        }
        methods::AgentExec::NAME => {
            let e: ExecParams = p(params)?;
            let a = agent(&mut s, &e.name)?;
            let code = if e.command.first().map(String::as_str) == Some("fail") {
                3
            } else {
                0
            };
            let mut text = e.command.join(" ");
            for (k, v) in &e.env {
                text.push_str(&format!(" {k}={v}"));
            }
            text.push('\n');
            if e.tty {
                // An interactive shell: a prompt on the PTY, and it stays open.
                let prompt = format!("\x1b[1m{}$\x1b[0m ", e.name);
                let out = ExecOutput {
                    exec_id: 1,
                    stream: ExecStream::Pty,
                    data: base64::encode(prompt.as_bytes()),
                };
                notes.push(Notification::new(
                    EXEC_OUTPUT,
                    serde_json::to_value(out).unwrap(),
                ));
                let started = ExecStarted {
                    exec_id: 1,
                    pid: 77,
                    workdir: a.spec.dir.clone(),
                    sandbox: None,
                };
                s.exec_size = Some((e.rows, e.cols));
                return ok(started);
            }
            let out = ExecOutput {
                exec_id: 1,
                stream: ExecStream::Stdout,
                data: base64::encode(text.as_bytes()),
            };
            notes.push(Notification::new(
                EXEC_OUTPUT,
                serde_json::to_value(out).unwrap(),
            ));
            let exit = ExecExit {
                exec_id: 1,
                code: Some(code),
                signal: None,
            };
            notes.push(Notification::new(
                EXEC_EXIT,
                serde_json::to_value(exit).unwrap(),
            ));
            ok(ExecStarted {
                exec_id: 1,
                pid: 77,
                workdir: a.spec.dir.clone(),
                sandbox: None,
            })
        }
        methods::ExecInput::NAME => {
            let i: ExecInputParams = p(params)?;
            let bytes =
                base64::decode(&i.data).map_err(|e| err(codes::INVALID_PARAMS, &e.to_string()))?;
            s.exec_input.extend(bytes);
            ok(())
        }
        methods::ExecResize::NAME => {
            let r: ExecResizeParams = p(params)?;
            s.exec_size = Some((r.rows, r.cols));
            ok(())
        }
        methods::TranscriptList::NAME => {
            let l: TranscriptListParams = p(params)?;
            agent(&mut s, &l.agent)?;
            ok(vec![transcript_info()])
        }
        methods::TranscriptGet::NAME => {
            let g: TranscriptGetParams = p(params)?;
            agent(&mut s, &g.agent)?;
            if !["last", "1798473600-3", "3"].contains(&g.session.as_str()) {
                return Err(err(
                    codes::NOT_FOUND,
                    &format!("{} has no transcript {:?}", g.agent, g.session),
                ));
            }
            // Two pages, so the CLI has to follow `next`.
            let all = transcript_records();
            let from = g.from.unwrap_or(0) as usize;
            let (records, next) = if from == 0 {
                (all[..3].to_vec(), Some(3))
            } else {
                (all[from..].to_vec(), None)
            };
            ok(TranscriptPage {
                info: transcript_info(),
                records,
                next,
            })
        }
        methods::TranscriptExport::NAME => {
            let x: TranscriptExportParams = p(params)?;
            agent(&mut s, &x.agent)?;
            let content = match x.format {
                ExportFormat::Markdown => {
                    "# reviewer: session 3\n\n## Prompt (owner)\n\n> review the PR\n".to_string()
                }
                ExportFormat::Jsonl => transcript_records()
                    .iter()
                    .map(|r| serde_json::to_string(r).unwrap() + "\n")
                    .collect(),
            };
            ok(TranscriptExportResult {
                id: "1798473600-3".into(),
                format: x.format,
                content,
            })
        }
        methods::DecisionList::NAME => {
            let l: DecisionListParams = p(params)?;
            let mut all = if s.decided { vec![] } else { vec![decision()] };
            all.extend(s.extra.iter().cloned());
            ok(all
                .into_iter()
                .filter(|d| l.agent.as_ref().is_none_or(|a| *a == d.agent))
                .collect::<Vec<_>>())
        }
        methods::DecisionAnswer::NAME => {
            let a: DecisionAnswerParams = p(params)?;
            if let Some(i) = s.extra.iter().position(|d| d.id == a.id) {
                let d = s.extra.remove(i);
                let answer = DecisionAnswer {
                    option: a.option,
                    text: a.text,
                    by: "owner".into(),
                    via: a.via,
                    at: T0 + 5,
                };
                events.push(Event::DecisionResolved {
                    id: d.id,
                    agent: d.agent,
                    answer: answer.clone(),
                });
                return ok(answer);
            }
            if a.id != "dec-1" {
                return Err(err(
                    codes::NOT_FOUND,
                    &format!("no decision {:?} is waiting", a.id),
                ));
            }
            if s.decided {
                return Err(err(codes::CONFLICT, "already decided by owner via cli"));
            }
            s.decided = true;
            let answer = DecisionAnswer {
                option: a.option,
                text: a.text,
                by: "owner".into(),
                via: a.via,
                at: T0 + 5,
            };
            events.push(Event::DecisionResolved {
                id: a.id,
                agent: "reviewer".into(),
                answer: answer.clone(),
            });
            ok(answer)
        }
        _ => Err(err(
            codes::METHOD_NOT_FOUND,
            &format!("unknown method {method:?}"),
        )),
    }
}

fn transcript_info() -> TranscriptInfo {
    TranscriptInfo {
        id: "1798473600-3".into(),
        session: 3,
        harness: "claude-code".into(),
        started_at: T0,
        ended_at: Some(T0 + 600),
        size: 4321,
        turns: 1,
        records: 5,
        active: false,
        synced: false,
    }
}

fn transcript_records() -> Vec<Record> {
    serde_json::from_value(json!([
        {"seq": 0, "at": T0 * 1000, "type": "start", "session": 3, "harness": "claude-code", "pid": 99},
        {"seq": 1, "at": T0 * 1000 + 1, "type": "prompt", "text": "review the PR", "origin": "owner"},
        {"seq": 2, "at": T0 * 1000 + 2, "type": "output", "stream": "agent", "text": "Looks good."},
        {"seq": 3, "at": T0 * 1000 + 3, "type": "turn_ended", "stop_reason": "end_turn"},
        {"seq": 4, "at": T0 * 1000 + 4, "type": "end", "reason": "stopped"}
    ]))
    .unwrap()
}

fn line_of<T: Serialize>(v: &T) -> String {
    let mut s = serde_json::to_string(v).unwrap();
    s.push('\n');
    s
}

/// Send `events` to every subscriber whose topics match.
fn broadcast(state: &Mutex<State>, events: Vec<Event>) {
    if events.is_empty() {
        return;
    }
    let subs = state.lock().unwrap().subs.clone();
    for ev in events {
        for (id, topics, w) in &subs {
            if !topics.is_empty() && !topics.contains(&ev.topic()) {
                continue;
            }
            let n = Notification::new(
                EVENT_NOTIFICATION,
                serde_json::to_value(EventNotification {
                    subscription: *id,
                    event: ev.clone(),
                })
                .unwrap(),
            );
            let _ = w.lock().unwrap().write_all(line_of(&n).as_bytes());
        }
    }
}

fn serve(stream: UnixStream, state: Arc<Mutex<State>>) {
    let w = Arc::new(Mutex::new(stream.try_clone().unwrap()));
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { return };
        let req: Request = serde_json::from_str(&line).unwrap();
        let mut notes = Vec::new();
        let mut events = Vec::new();
        let resp = if req.method == methods::Subscribe::NAME {
            let sp: SubscribeParams = serde_json::from_value(req.params).unwrap_or_default();
            let mut s = state.lock().unwrap();
            let id = s.subs.len() as u64 + 1;
            s.subs.push((id, sp.topics, w.clone()));
            Response::ok(
                req.id,
                serde_json::to_value(SubscribeResult { subscription: id }).unwrap(),
            )
        } else {
            match handle(&state, &req.method, req.params, &mut notes, &mut events) {
                Ok(v) => Response::ok(req.id, v),
                Err(e) => Response::err(req.id, e),
            }
        };
        let mut out = line_of(&resp);
        for n in notes {
            out.push_str(&line_of(&n));
        }
        if w.lock().unwrap().write_all(out.as_bytes()).is_err() {
            return;
        }
        broadcast(&state, events);
        // logs -f: end the stream after its events so the CLI exits.
        if req.method == methods::AgentLogs::NAME && line.contains("\"follow\":true") {
            return;
        }
    }
}

pub struct Fake {
    pub dir: PathBuf,
    pub state: Arc<Mutex<State>>,
}

impl Fake {
    pub fn start() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "cortadis-fake-{}-{}",
            std::process::id(),
            rand_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let listener = UnixListener::bind(dir.join("daemon.sock")).unwrap();
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        std::thread::spawn(move || {
            for s in listener.incoming().flatten() {
                let st = state.clone();
                std::thread::spawn(move || serve(s, st));
            }
        });
        Self { dir, state: shared }
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.join("daemon.sock")
    }

    /// Send an event to every subscriber, as the daemon would. `DecisionRequested`
    /// also queues the decision for `decision.list` and `decision.answer`.
    pub fn emit(&self, event: Event) {
        if let Event::DecisionRequested { decision } = &event {
            self.state.lock().unwrap().extra.push(decision.clone());
        }
        broadcast(&self.state, vec![event]);
    }

    /// How many connections have subscribed to events.
    pub fn subscribers(&self) -> usize {
        self.state.lock().unwrap().subs.len()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub fn rand_suffix() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::SeqCst)
}
