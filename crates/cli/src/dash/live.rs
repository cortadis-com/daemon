//! The dashboard's daemon source: fills the `Snapshot` from the daemon's local API and
//! keeps it current from `events.subscribe`, and turns the view's `Action`s into the same
//! calls the CLI commands make.
//!
//! One connection per source. A reader thread owns the socket's read side: responses go
//! to the call waiting for them, notifications (events, exec output) to a queue, and each
//! one wakes the main loop through the waker, which then calls `tick` to apply them. No
//! polling: with the daemon up the main loop sleeps until a key or an event. When the
//! daemon isn't there the source says so (`Link::Down`) and tries again on a backoff
//! timer, or at once on `retry`.

use super::source::{
    Action, Agent, Choice, Decision, DecisionKind, Elsewhere, Harness, Link, LogKind, LogLine,
    Machine, Pty, Session, Snapshot, Source, Status,
};
use super::spec;
use crate::daemon::fail::{self, Failure};
use cortadis_daemon_protocol::agent::{
    AgentInfo, AgentState, CreateParams, Directory, ExitReason, GitDiff, NameParams, OnTimeout,
    RmParams, RoomParams, RunParams, UpdateParams,
};
use cortadis_daemon_protocol::base64;
use cortadis_daemon_protocol::client::ClientError;
use cortadis_daemon_protocol::daemon::DaemonStatus;
use cortadis_daemon_protocol::decision::{
    self as proto_decision, DecisionAnswerParams, DecisionListParams,
};
use cortadis_daemon_protocol::events::{
    Event, EventNotification, OutputStream, SubscribeParams, Topic,
};
use cortadis_daemon_protocol::exec::{
    EXEC_EXIT, EXEC_OUTPUT, ExecExit, ExecInputParams, ExecKillParams, ExecOutput, ExecParams,
    ExecResizeParams, ExecStarted,
};
use cortadis_daemon_protocol::handshake::HelloParams;
use cortadis_daemon_protocol::harness::{
    HarnessInfo, HarnessListParams, HarnessLoginParams, HarnessProtocol, HarnessSetParams, Usage,
};
use cortadis_daemon_protocol::methods::{self, Method};
use cortadis_daemon_protocol::rpc::{
    EVENT_NOTIFICATION, Id, Incoming, Notification, Request, Response,
};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Wakes the main loop when something arrived from the daemon.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// How long a call may take. `agent.stop` waits for the harness to exit.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// Reconnect backoff: 1s, 2s, 4s, ... up to this.
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Session lines kept per dashboard (all agents together).
const MAX_LOGS: usize = 2000;
/// History loaded per agent on connect.
const HISTORY: u32 = 200;

type Pending = Arc<Mutex<HashMap<i64, Sender<Response>>>>;

/// One connection after the handshake: a shared writer and the reader thread's queues.
struct Conn {
    writer: Mutex<UnixStream>,
    next_id: Mutex<i64>,
    pending: Pending,
    notes: Receiver<Notification>,
    socket: String,
}

impl Conn {
    fn open(socket: &std::path::Path, wake: Waker) -> Result<Self, Failure> {
        let shown = socket.display().to_string();
        let io = |e: std::io::Error| fail::from_client(ClientError::Io(e), &shown, None);
        let stream = UnixStream::connect(socket).map_err(io)?;
        let read = stream.try_clone().map_err(io)?;
        let pending: Pending = Arc::default();
        let (tx, notes) = mpsc::channel();
        let waiting = pending.clone();
        std::thread::spawn(move || read_loop(read, waiting, tx, wake));
        let conn = Self {
            writer: Mutex::new(stream),
            next_id: Mutex::new(1),
            pending,
            notes,
            socket: shown,
        };
        conn.call_raw(
            methods::Hello::NAME,
            serde_json::to_value(HelloParams::new(crate::daemon::conn::client_name()))
                .unwrap_or_default(),
            None,
        )?;
        Ok(conn)
    }

    fn send(&self, method: &str, params: Value) -> Result<i64, Failure> {
        let id = {
            let mut n = self.next_id.lock().unwrap_or_else(|e| e.into_inner());
            *n += 1;
            *n
        };
        let mut line =
            serde_json::to_vec(&Request::new(Id::Num(id), method, params)).unwrap_or_default();
        line.push(b'\n');
        self.writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_all(&line)
            .map_err(|e| fail::from_client(ClientError::Io(e), &self.socket, None))?;
        Ok(id)
    }

    fn call_raw(&self, method: &str, params: Value, agent: Option<&str>) -> Result<Value, Failure> {
        let (tx, rx) = mpsc::channel();
        // Registered before sending, so a quick answer can't miss it.
        let id = {
            let mut n = self.next_id.lock().unwrap_or_else(|e| e.into_inner());
            *n += 1;
            *n
        };
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        let mut line =
            serde_json::to_vec(&Request::new(Id::Num(id), method, params)).unwrap_or_default();
        line.push(b'\n');
        let written = self
            .writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_all(&line);
        if let Err(e) = written {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(fail::from_client(ClientError::Io(e), &self.socket, agent));
        }
        let resp = rx.recv_timeout(CALL_TIMEOUT).map_err(|e| {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            match e {
                mpsc::RecvTimeoutError::Timeout => Failure::new(
                    "TIMEOUT",
                    fail::exit::ERROR,
                    format!("the daemon did not answer {method} in time"),
                ),
                mpsc::RecvTimeoutError::Disconnected => {
                    fail::from_client(ClientError::Closed, &self.socket, agent)
                }
            }
        })?;
        resp.into_result()
            .map_err(|e| fail::from_client(ClientError::Rpc(e), &self.socket, agent))
    }

    fn call<M: Method>(
        &self,
        params: &M::Params,
        agent: Option<&str>,
    ) -> Result<M::Result, Failure> {
        let v = self.call_raw(
            M::NAME,
            serde_json::to_value(params).unwrap_or_default(),
            agent,
        )?;
        serde_json::from_value(v).map_err(|e| {
            fail::from_client(ClientError::Protocol(e.to_string()), &self.socket, agent)
        })
    }

    /// A request whose answer nobody waits for (keystrokes, resizes).
    fn fire<M: Method>(&self, params: &M::Params) {
        let _ = self.send(M::NAME, serde_json::to_value(params).unwrap_or_default());
    }
}

/// The reader thread: answers to their callers, notifications to the queue, a wake-up
/// for each. Ends when the daemon closes the connection (the queue then disconnects).
fn read_loop(stream: UnixStream, pending: Pending, notes: Sender<Notification>, wake: Waker) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        match Incoming::parse(&line) {
            Ok(Incoming::Response(r)) => {
                let id = match &r.id {
                    Some(Id::Num(n)) => Some(*n),
                    _ => None,
                };
                let waiter = id.and_then(|id| {
                    pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id)
                });
                if let Some(tx) = waiter {
                    let _ = tx.send(r);
                }
            }
            Ok(Incoming::Notification(n)) => {
                if notes.send(n).is_err() {
                    break;
                }
                wake();
            }
            Err(_) => {}
        }
    }
    pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
    drop(notes);
    wake();
}

/// The daemon isn't reachable: why, and when to try again.
struct Down {
    reason: String,
    next: Instant,
    attempts: u32,
}

/// The open sandbox shell: its exec on this connection and its screen.
struct Shell {
    exec_id: u64,
    pty: Pty,
}

pub struct DaemonSource {
    socket: PathBuf,
    wake: Waker,
    conn: Option<Conn>,
    down: Option<Down>,
    status: Option<DaemonStatus>,
    agents: Vec<AgentInfo>,
    harnesses: Vec<HarnessInfo>,
    decisions: Vec<proto_decision::Decision>,
    /// Every Cortadis agent of the owner (`agent.directory`); empty from a daemon
    /// that does not know it.
    directory: Directory,
    shell: Option<Shell>,
    account: String,
    server: String,
    /// A fixed "now" for tests, so ages and countdowns don't move.
    pinned_now: Option<u64>,
    /// This machine's system, as the machine panel shows it.
    os: String,
    snap: Snapshot,
}

/// Unix seconds now.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `14m`, `2h`, `3d`: how long ago (or how long from now) a unix time is.
fn ago(secs: u64) -> String {
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{}m", secs / 60),
        3600..86400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

fn span(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        _ => format!("{}h {}m", secs / 3600, secs % 3600 / 60),
    }
}

fn clock() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

fn short_tokens(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..1_000_000 => format!("{}k", n / 1000),
        _ => format!("{}M", n / 1_000_000),
    }
}

/// `29k/1M context · $0.21 · 3 turns`
fn usage_text(u: Option<&Usage>) -> String {
    let Some(u) = u else {
        return "no usage yet".into();
    };
    let mut parts = Vec::new();
    match (u.context_used, u.context_size) {
        (Some(used), Some(size)) => parts.push(format!(
            "{}/{} context",
            short_tokens(used),
            short_tokens(size)
        )),
        (Some(used), None) => parts.push(format!("{} context", short_tokens(used))),
        _ => {}
    }
    if let Some(c) = u.cost {
        let cur = u.currency.as_deref().unwrap_or("USD");
        parts.push(if cur == "USD" {
            format!("${c:.2}")
        } else {
            format!("{c:.2} {cur}")
        });
    }
    if u.turns > 0 {
        parts.push(format!(
            "{} turn{}",
            u.turns,
            if u.turns == 1 { "" } else { "s" }
        ));
    }
    if parts.is_empty() {
        "no usage yet".into()
    } else {
        parts.join(" · ")
    }
}

/// What a failed call says on the note line: the message and what to do.
fn say(f: Failure) -> String {
    match f.hint {
        Some(h) => format!("{}: {h}", f.message),
        None => f.message,
    }
}

fn kind_of(stream: OutputStream) -> LogKind {
    match stream {
        OutputStream::Daemon | OutputStream::Usage => LogKind::System,
        OutputStream::Agent | OutputStream::Stdout => LogKind::Output,
        OutputStream::Thought => LogKind::Thought,
        OutputStream::Tool => LogKind::Tool,
        OutputStream::Plan => LogKind::Plan,
        // Harnesses write diagnostics there (timings, debug lines); real
        // failures reach the log as the daemon's own `-- harness error` lines.
        OutputStream::Stderr => LogKind::Harness,
    }
}

/// The daemon's own session lines start with `-- ` (sessions starting and ending, turns,
/// shells, errors) and prompts with `> `; anything else is the harness's output.
fn classify(line: &str) -> (LogKind, &str) {
    if let Some(t) = line.strip_prefix("-- ") {
        let kind = if t.starts_with("turn ended") {
            LogKind::Done
        } else if t.starts_with("harness error")
            || t.starts_with("turn failed")
            || t.starts_with("restart failed")
            || (t.starts_with("session ")
                && (t.contains(" crashed") || t.contains(" killed by signal")))
        {
            LogKind::Error
        } else {
            LogKind::System
        };
        (kind, t)
    } else if let Some(t) = line.strip_prefix("> ") {
        (LogKind::Prompt, t)
    } else if let Some(t) = line.strip_prefix("   ") {
        // The daemon's details under its own line (`   exec 3 sandbox: ...`).
        (LogKind::System, t.trim_start())
    } else {
        (LogKind::Output, line)
    }
}

/// A line from the session log file, which keeps no stream and no time.
fn history_line(agent: &str, line: &str) -> LogLine {
    let (kind, text) = classify(line);
    LogLine {
        at: "--:--:--".into(),
        agent: agent.into(),
        kind,
        text: text.into(),
        partial: false,
    }
}

impl DaemonSource {
    /// Connects now; when the daemon isn't there the source starts down and retries.
    pub fn new(socket: PathBuf, wake: Waker, account: String, server: String) -> Self {
        let mut s = Self {
            socket,
            wake,
            conn: None,
            down: None,
            status: None,
            agents: Vec::new(),
            harnesses: Vec::new(),
            decisions: Vec::new(),
            directory: Directory::default(),
            shell: None,
            account,
            server,
            pinned_now: None,
            os: format!("{} · {}", std::env::consts::OS, std::env::consts::ARCH),
            snap: Snapshot {
                machine: Machine {
                    name: String::new(),
                    os: String::new(),
                    daemon_version: String::new(),
                    online: false,
                    signed_in_as: String::new(),
                    server: String::new(),
                    link: String::new(),
                    signed_out: None,
                    cores: 0,
                    max_running: 0,
                    keychain: String::new(),
                },
                harnesses: Vec::new(),
                agents: Vec::new(),
                others: Vec::new(),
                logs: Vec::new(),
                decisions: Vec::new(),
            },
        };
        s.connect();
        s
    }

    fn connect(&mut self) {
        match self.load() {
            Ok(()) => self.down = None,
            Err(f) => {
                self.conn = None;
                self.shell = None;
                let attempts = self.down.as_ref().map_or(0, |d| d.attempts + 1);
                let wait = Duration::from_secs(1u64 << attempts.min(5)).min(MAX_BACKOFF);
                self.down = Some(Down {
                    reason: f.message,
                    next: Instant::now() + wait,
                    attempts,
                });
            }
        }
        self.rebuild();
    }

    /// Handshake, subscribe, then read everything once. Events that arrive meanwhile
    /// queue up and are applied on the next tick.
    fn load(&mut self) -> Result<(), Failure> {
        let conn = Conn::open(&self.socket, self.wake.clone())?;
        conn.call::<methods::Subscribe>(
            &SubscribeParams {
                topics: vec![Topic::Daemon, Topic::Agent, Topic::Session, Topic::Decision],
                agent: None,
            },
            None,
        )?;
        self.status = Some(conn.call::<methods::DaemonStatus>(&(), None)?);
        self.harnesses = conn.call::<methods::HarnessList>(&HarnessListParams::default(), None)?;
        self.agents = conn.call::<methods::AgentList>(
            &cortadis_daemon_protocol::agent::ListParams { all: true },
            None,
        )?;
        self.agents.sort_by(|a, b| a.spec.name.cmp(&b.spec.name));
        self.decisions =
            conn.call::<methods::DecisionList>(&DecisionListParams::default(), None)?;
        self.directory = conn
            .call::<methods::AgentDirectory>(&(), None)
            .unwrap_or_default();
        self.snap.logs.clear();
        for a in &self.agents {
            let name = a.spec.name.clone();
            let params = cortadis_daemon_protocol::agent::LogsParams {
                name: name.clone(),
                follow: false,
                tail: Some(HISTORY),
            };
            if let Ok(r) = conn.call::<methods::AgentLogs>(&params, Some(&name)) {
                self.snap
                    .logs
                    .extend(r.lines.iter().map(|l| history_line(&name, l)));
            }
        }
        self.conn = Some(conn);
        Ok(())
    }

    /// Read the owner's Cortadis agents again (an agent left this machine).
    fn refresh_directory(&mut self) {
        if let Some(c) = self.conn.as_ref()
            && let Ok(d) = c.call::<methods::AgentDirectory>(&(), None)
        {
            self.directory = d;
        }
    }

    fn go_down(&mut self, reason: String) {
        self.conn = None;
        if let Some(s) = self.shell.as_mut() {
            s.pty.exited = Some("connection lost".into());
        }
        self.down = Some(Down {
            reason,
            next: Instant::now() + Duration::from_secs(1),
            attempts: 0,
        });
        self.rebuild();
    }

    fn conn(&self) -> Result<&Conn, String> {
        self.conn
            .as_ref()
            .ok_or_else(|| "Not connected to the daemon.".to_owned())
    }

    fn upsert(&mut self, info: AgentInfo) {
        match self
            .agents
            .iter_mut()
            .find(|a| a.spec.name == info.spec.name)
        {
            Some(a) => *a = info,
            None => {
                self.agents.push(info);
                self.agents.sort_by(|a, b| a.spec.name.cmp(&b.spec.name));
            }
        }
    }

    fn upsert_harness(&mut self, h: HarnessInfo) {
        if let Some(x) = self.harnesses.iter_mut().find(|x| x.name == h.name) {
            *x = h;
        }
    }

    fn log(&mut self, agent: &str, kind: LogKind, text: impl Into<String>) {
        self.snap.logs.push(LogLine {
            at: clock(),
            agent: agent.into(),
            kind,
            text: text.into(),
            partial: false,
        });
        self.trim_logs();
    }

    fn trim_logs(&mut self) {
        let extra = self.snap.logs.len().saturating_sub(MAX_LOGS);
        self.snap.logs.drain(..extra);
    }

    /// Streamed output: pieces grow one partial line until the full line replaces it.
    fn output(&mut self, agent: &str, stream: OutputStream, line: String, partial: bool) {
        let (kind, line) = match stream {
            OutputStream::Daemon if !partial => {
                let (kind, text) = classify(&line);
                (kind, text.to_owned())
            }
            _ => (kind_of(stream), line),
        };
        let open = self
            .snap
            .logs
            .iter()
            .rposition(|l| l.partial && l.agent == agent && l.kind == kind);
        match (open, partial) {
            (Some(i), true) => self.snap.logs[i].text.push_str(&line),
            (Some(i), false) => {
                let l = &mut self.snap.logs[i];
                l.text = line;
                l.partial = false;
            }
            (None, _) => {
                self.snap.logs.push(LogLine {
                    at: clock(),
                    agent: agent.into(),
                    kind,
                    text: line,
                    partial,
                });
                self.trim_logs();
            }
        }
    }

    fn apply(&mut self, n: Notification) {
        match n.method.as_str() {
            EVENT_NOTIFICATION => {
                let Ok(ev) = serde_json::from_value::<EventNotification>(n.params) else {
                    return;
                };
                self.event(ev.event);
            }
            EXEC_OUTPUT => {
                let Ok(o) = serde_json::from_value::<ExecOutput>(n.params) else {
                    return;
                };
                if let Some(s) = self.shell.as_mut().filter(|s| s.exec_id == o.exec_id)
                    && let Ok(bytes) = base64::decode(&o.data)
                {
                    s.pty.screen.process(&bytes);
                }
            }
            EXEC_EXIT => {
                let Ok(x) = serde_json::from_value::<ExecExit>(n.params) else {
                    return;
                };
                if let Some(s) = self.shell.as_mut().filter(|s| s.exec_id == x.exec_id) {
                    s.pty.exited = Some(match (x.code, x.signal) {
                        (Some(c), _) => format!("exited {c}"),
                        (None, Some(sig)) => format!("killed by signal {sig}"),
                        _ => "exited".into(),
                    });
                }
            }
            _ => {}
        }
    }

    fn event(&mut self, ev: Event) {
        match ev {
            Event::DaemonShuttingDown => self.go_down("the daemon is shutting down".into()),
            Event::LinkChanged { account, link } => {
                if let Some(s) = self.status.as_mut() {
                    s.account = account;
                    s.link = link;
                }
            }
            Event::AgentCreated { agent } => {
                let name = agent.spec.name.clone();
                if !self.agents.iter().any(|a| a.spec.name == name) {
                    self.log(
                        &name,
                        LogKind::System,
                        "created; nothing runs until you start it",
                    );
                }
                self.upsert(agent);
            }
            Event::AgentUpdated { agent } => self.upsert(agent),
            Event::AgentRemoved { name } => {
                self.agents.retain(|a| a.spec.name != name);
                self.decisions.retain(|d| d.agent != name);
                // Its Cortadis agent stays (unless retired): list it again as elsewhere.
                self.refresh_directory();
            }
            // The daemon writes its own session lines for these (`-- session 2 started`,
            // `-- turn ended: end_turn`, shells), which arrive as SessionOutput.
            Event::SessionStarted { .. }
            | Event::SessionExited { .. }
            | Event::ShellOpened { .. }
            | Event::ShellClosed { .. } => {}
            // For ACP clients attached to a session; the dashboard reads the session lines.
            Event::AcpUpdate { .. } | Event::DriverChanged { .. } => {}
            Event::SessionOutput {
                name,
                stream,
                line,
                partial,
                ..
            } => self.output(&name, stream, line, partial),
            Event::SessionTurnEnded { name, usage, .. } => {
                if let Some(s) = self
                    .agents
                    .iter_mut()
                    .find(|a| a.spec.name == name)
                    .and_then(|a| a.session.as_mut())
                {
                    s.busy = false;
                    if usage.is_some() {
                        s.usage = usage;
                    }
                }
            }
            Event::DecisionRequested { decision } => {
                if !self.decisions.iter().any(|d| d.id == decision.id) {
                    self.log(
                        &decision.agent,
                        LogKind::Decision,
                        format!("asks: {} ({})", decision.prompt, decision.id),
                    );
                    self.decisions.push(decision);
                }
            }
            Event::DecisionResolved { id, agent, answer } => {
                self.decisions.retain(|d| d.id != id);
                let what = answer
                    .option
                    .clone()
                    .or_else(|| answer.text.as_ref().map(|t| format!("{t:?}")))
                    .unwrap_or_else(|| "settled".into());
                self.log(
                    &agent,
                    LogKind::Decision,
                    format!("{id}: {what} by {} via {}", answer.by, answer.via),
                );
            }
        }
    }

    /// The snapshot the view reads, from the daemon's own records.
    fn rebuild(&mut self) {
        let t = self.pinned_now.unwrap_or_else(now);
        let st = self.status.as_ref();
        self.snap.machine = Machine {
            name: st.map(|s| s.machine.clone()).unwrap_or_default(),
            os: self.os.clone(),
            daemon_version: st.map(|s| s.version.clone()).unwrap_or_default(),
            online: self.conn.is_some(),
            signed_in_as: st
                .and_then(|s| s.account.as_ref())
                .map(|a| {
                    if a.handle.is_empty() {
                        "signed in".into()
                    } else {
                        format!("@{}", a.handle)
                    }
                })
                .unwrap_or_else(|| {
                    if st.is_some_and(|s| {
                        s.link.state == cortadis_daemon_protocol::daemon::LinkState::SignedOut
                    }) {
                        "signed out".into()
                    } else {
                        self.account.clone()
                    }
                }),
            server: st
                .and_then(|s| s.account.as_ref())
                .map(|a| a.server.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| self.server.clone()),
            link: st
                .map(|s| match s.link.state {
                    cortadis_daemon_protocol::daemon::LinkState::Connected => "connected",
                    cortadis_daemon_protocol::daemon::LinkState::Reconnecting => "reconnecting",
                    cortadis_daemon_protocol::daemon::LinkState::Offline => "offline",
                    cortadis_daemon_protocol::daemon::LinkState::SignedOut => "signed out",
                })
                .unwrap_or("offline")
                .into(),
            signed_out: st.and_then(|s| {
                (s.link.state == cortadis_daemon_protocol::daemon::LinkState::SignedOut)
                    .then(|| s.link.signed_out_message())
            }),
            cores: std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .unwrap_or(0),
            max_running: st.map_or(0, |s| s.max_running as usize),
            keychain: st.map(|s| s.keychain.clone()).unwrap_or_default(),
        };
        self.snap.harnesses = self.harnesses.iter().map(harness).collect();
        let decisions = &self.decisions;
        self.snap.agents = self.agents.iter().map(|a| agent(a, decisions, t)).collect();
        let here: Vec<&str> = self.agents.iter().map(|a| a.spec.name.as_str()).collect();
        self.snap.others = self
            .directory
            .agents
            .iter()
            .filter(|e| e.local.is_none() && !here.contains(&e.name.as_str()))
            .map(|e| Elsewhere {
                name: e.name.clone(),
                handle: e
                    .cortadis
                    .as_ref()
                    .map(|c| c.handle.clone())
                    .unwrap_or_default(),
                machine: e.machine.clone(),
                online: e.attached,
            })
            .collect();
        let specs: BTreeMap<&str, OnTimeout> = self
            .agents
            .iter()
            .map(|a| (a.spec.name.as_str(), a.spec.decisions.on_timeout))
            .collect();
        self.snap.decisions = self
            .decisions
            .iter()
            .map(|d| decision(d, specs.get(d.agent.as_str()).copied(), t))
            .collect();
    }

    fn act_inner(&mut self, action: &Action) -> Result<(), Failure> {
        let Some(c) = self.conn.as_ref() else {
            return Err(Failure::new(
                "DAEMON_NOT_RUNNING",
                fail::exit::DAEMON_NOT_RUNNING,
                "not connected to the daemon",
            ));
        };
        let name = |n: &str| NameParams { name: n.to_owned() };
        match action {
            Action::RunHere(_) => return Err(Failure::usage("pick a harness for it first")),
            Action::Create(spec) | Action::CreateHere(spec) => {
                let move_here = matches!(action, Action::CreateHere(_));
                let info = c.call::<methods::AgentCreate>(
                    &CreateParams {
                        spec: spec.clone(),
                        move_here,
                    },
                    Some(&spec.name),
                )?;
                if !self.agents.iter().any(|a| a.spec.name == info.spec.name) {
                    self.log(
                        &info.spec.name,
                        LogKind::System,
                        "created; nothing runs until you start it",
                    );
                }
                self.upsert(info);
            }
            Action::Update(new) => {
                let old = self
                    .agents
                    .iter()
                    .find(|a| a.spec.name == new.name)
                    .map(|a| a.spec.clone());
                let Some(old) = old else {
                    return Err(Failure::new(
                        "NOT_FOUND",
                        fail::exit::NOT_FOUND,
                        format!("no agent named {:?}", new.name),
                    ));
                };
                let patch = spec::diff(&old, new);
                let info = c.call::<methods::AgentUpdate>(
                    &UpdateParams {
                        name: old.name.clone(),
                        patch,
                    },
                    Some(&old.name),
                )?;
                let live = info.state == AgentState::Running;
                self.upsert(info);
                self.log(
                    &new.name,
                    LogKind::System,
                    if live {
                        "spec updated; applies from the next session"
                    } else {
                        "spec updated"
                    },
                );
            }
            Action::Run(n) => {
                let info = c.call::<methods::AgentRun>(
                    &RunParams {
                        name: n.clone(),
                        ..RunParams::default()
                    },
                    Some(n),
                )?;
                self.upsert(info);
            }
            Action::Stop(n) => {
                let info = c.call::<methods::AgentStop>(&name(n), Some(n))?;
                self.upsert(info);
            }
            Action::Restart(n) => {
                let info = c.call::<methods::AgentRestart>(&name(n), Some(n))?;
                self.upsert(info);
            }
            Action::Cancel(n) => {
                let info = c.call::<methods::AgentCancel>(&name(n), Some(n))?;
                self.upsert(info);
            }
            Action::Remove(n) => {
                c.call::<methods::AgentRm>(
                    &RmParams {
                        name: n.clone(),
                        retire: false,
                    },
                    Some(n),
                )?;
                self.agents.retain(|a| a.spec.name != *n);
                self.decisions.retain(|d| d.agent != *n);
            }
            Action::Join(n, room) | Action::Leave(n, room) => {
                let p = RoomParams {
                    name: n.clone(),
                    room: room.clone(),
                };
                let info = if matches!(action, Action::Join(..)) {
                    c.call::<methods::AgentJoin>(&p, Some(n))?
                } else {
                    c.call::<methods::AgentLeave>(&p, Some(n))?
                };
                self.upsert(info);
            }
            Action::EnableHarness(h) | Action::DisableHarness(h) => {
                let enabled = matches!(action, Action::EnableHarness(_));
                let info = c.call::<methods::HarnessSet>(
                    &HarnessSetParams {
                        name: h.clone(),
                        enabled: Some(enabled),
                    },
                    None,
                )?;
                self.upsert_harness(info);
            }
            Action::Login(h, token) => {
                let info = c.call::<methods::HarnessLogin>(
                    &HarnessLoginParams {
                        name: h.clone(),
                        token: token.clone(),
                    },
                    None,
                )?;
                self.upsert_harness(info);
            }
            Action::TrustGit(n) => {
                c.call::<methods::AgentTrustGit>(&name(n), Some(n))?;
                self.log(
                    n,
                    LogKind::System,
                    "accepted the current git settings as the baseline",
                );
            }
            Action::Approve(id)
            | Action::Deny(id)
            | Action::Decide(id, _)
            | Action::DecideText(id, _) => {
                let (option, text) = match action {
                    Action::Approve(_) | Action::Deny(_) => {
                        let d = self.decisions.iter().find(|d| d.id == *id);
                        (
                            Some(crate::daemon::pick(d, matches!(action, Action::Approve(_)))),
                            None,
                        )
                    }
                    Action::Decide(_, v) => (Some(v.clone()), None),
                    Action::DecideText(_, t) => (None, Some(t.clone())),
                    _ => unreachable!(),
                };
                c.call::<methods::DecisionAnswer>(
                    &DecisionAnswerParams {
                        id: id.clone(),
                        option,
                        text,
                        via: "dashboard".into(),
                    },
                    None,
                )?;
                self.decisions.retain(|d| d.id != *id);
            }
        }
        Ok(())
    }
}

fn harness(h: &HarnessInfo) -> Harness {
    let via = match (h.protocol, h.ready) {
        (HarnessProtocol::None, _) => "no adapter yet".to_owned(),
        (HarnessProtocol::Acp, true) => {
            format!("ACP via {}", h.command.first().cloned().unwrap_or_default())
        }
        (HarnessProtocol::Acp, false) => "ACP adapter missing".to_owned(),
    };
    Harness {
        id: h.name.clone(),
        name: h.display_name.clone(),
        command: h
            .cli
            .clone()
            .or_else(|| h.command.first().cloned())
            .unwrap_or_else(|| h.name.clone()),
        version: h.installed.then(|| {
            h.cli_version
                .clone()
                .or_else(|| h.version.clone())
                .unwrap_or_else(|| "installed".into())
        }),
        signed_in: h.signed_in,
        enabled: h.enabled,
        via,
        ready: h.ready,
        token_env: h.token_env.clone(),
        token_stored: h.token_stored,
        note: h
            .note
            .clone()
            .or_else(|| h.install_hint.clone().filter(|_| h.installed && !h.ready)),
        install_url: h.install_url.clone(),
    }
}

fn agent(a: &AgentInfo, decisions: &[proto_decision::Decision], t: u64) -> Agent {
    let exit_reason = a.last_exit.as_ref().map(|e| e.reason);
    let status = match a.state {
        AgentState::Running
            if a.session
                .as_ref()
                .is_some_and(|s| s.harness_session.is_some()) =>
        {
            Status::Running
        }
        AgentState::Running => Status::Starting,
        AgentState::Queued => Status::Queued,
        AgentState::Paused => Status::Paused,
        AgentState::Exited if exit_reason == Some(ExitReason::Crashed) => Status::Failed,
        AgentState::Created | AgentState::Stopped | AgentState::Exited => Status::Stopped,
    };
    let since = match (&a.session, &a.last_exit) {
        (Some(s), _) => ago(t.saturating_sub(s.started_at)),
        (None, Some(e)) => ago(t.saturating_sub(e.at)),
        _ => "new".into(),
    };
    let waiting = decisions.iter().any(|d| d.agent == a.spec.name);
    let session = a.session.as_ref().map(|s| Session {
        step: if waiting {
            "waiting on a decision".into()
        } else if s.busy {
            match s.queued_prompts {
                0 => "working on a prompt".into(),
                n => format!("working on a prompt, {n} more queued"),
            }
        } else if status == Status::Starting {
            "starting harness".into()
        } else {
            "idle, waiting for a request".into()
        },
        usage: usage_text(s.usage.as_ref()),
        elapsed: span(t.saturating_sub(s.started_at)),
    });
    let reason = a.paused.clone().or_else(|| match &a.last_exit {
        Some(e) if a.session.is_none() && e.reason == ExitReason::Crashed => {
            Some(match (e.code, e.signal) {
                (Some(c), _) => format!("the harness crashed (exit {c}); s starts it again"),
                (None, Some(s)) => {
                    format!("the harness was killed (signal {s}); s starts it again")
                }
                _ => "the harness crashed; s starts it again".into(),
            })
        }
        _ => None,
    });
    Agent {
        spec: a.spec.clone(),
        status,
        since,
        session,
        reason,
        sandbox: a
            .session
            .as_ref()
            .and_then(|s| s.sandbox.as_ref())
            .map(|s| s.backend.clone()),
    }
}

fn decision(d: &proto_decision::Decision, on_timeout: Option<OnTimeout>, t: u64) -> Decision {
    let kind = match d.kind {
        proto_decision::DecisionKind::Permission => DecisionKind::Permission,
        proto_decision::DecisionKind::Question => DecisionKind::Question,
        proto_decision::DecisionKind::Plan => DecisionKind::Plan,
        proto_decision::DecisionKind::Trust => DecisionKind::TrustGate,
    };
    let timeout = match d.deadline {
        None => "waits for you".to_owned(),
        Some(at) => {
            let left = ago(at.saturating_sub(t));
            let left = if left == "just now" {
                "a moment".to_owned()
            } else {
                left
            };
            match on_timeout {
                Some(OnTimeout::Recommended) if d.recommended.is_some() => {
                    format!("takes the recommended in {left}")
                }
                _ => format!("denied in {left}"),
            }
        }
    };
    // A plan's `changes` option is the free-text button ("Request changes"), which
    // sends the changes as text.
    let options: Vec<&proto_decision::DecisionOption> = d
        .options
        .iter()
        .filter(|o| {
            !(kind == DecisionKind::Plan && d.allow_text && o.id == proto_decision::plan::CHANGES)
        })
        .collect();
    // One of several questions the harness asked at once.
    let prompt = match (
        d.context
            .extra
            .pointer("/question/index")
            .and_then(|v| v.as_u64()),
        d.context
            .extra
            .pointer("/question/of")
            .and_then(|v| v.as_u64()),
    ) {
        (Some(i), Some(n)) if n > 1 => format!("{} ({i} of {n})", d.prompt),
        _ => d.prompt.clone(),
    };
    let free_text = d.allow_text.then(|| match kind {
        DecisionKind::Plan => "Request changes".into(),
        _ if options.is_empty() => "Answer".into(),
        _ => "Something else".into(),
    });
    Decision {
        id: d.id.clone(),
        agent: d.agent.clone(),
        kind,
        prompt,
        context: d
            .context
            .detail
            .as_deref()
            .map(|s| s.lines().map(str::to_owned).collect())
            .unwrap_or_default(),
        choices: options
            .iter()
            .map(|o| Choice {
                label: o.label.clone(),
                value: o.id.clone(),
            })
            .collect(),
        recommended: d
            .recommended
            .as_ref()
            .and_then(|r| options.iter().position(|o| o.id == *r)),
        free_text,
        room: d.context.room.clone().unwrap_or_else(|| "no room".into()),
        asked_by: d
            .context
            .requested_by
            .clone()
            .unwrap_or_else(|| "the agent".into()),
        age: ago(t.saturating_sub(d.asked_at)),
        timeout,
    }
}

impl Source for DaemonSource {
    fn snapshot(&self) -> &Snapshot {
        &self.snap
    }

    fn act(&mut self, action: &Action) -> Result<(), String> {
        let r = self.act_inner(action).map_err(say);
        self.rebuild();
        r
    }

    fn tick(&mut self) {
        if let Some(d) = &self.down {
            if Instant::now() >= d.next {
                self.connect();
            }
            return;
        }
        let mut lost = false;
        while let Some(next) = self.conn.as_ref().map(|c| c.notes.try_recv()) {
            match next {
                Ok(n) => self.apply(n),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    lost = true;
                    break;
                }
            }
        }
        if lost {
            self.go_down("the daemon closed the connection".into());
        } else {
            self.rebuild();
        }
    }

    fn next_tick(&self) -> Option<Duration> {
        // Down: wake for the next attempt, and each second for the countdown.
        self.down.as_ref().map(|d| {
            d.next
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(1))
        })
    }

    fn shell(&mut self, _agent: &str, _line: &str) -> Vec<String> {
        Vec::new()
    }

    fn is_demo(&self) -> bool {
        false
    }

    fn link(&self) -> Link {
        match &self.down {
            None => Link::Up,
            Some(d) => Link::Down {
                reason: d.reason.clone(),
                retry_in: Some(d.next.saturating_duration_since(Instant::now())),
            },
        }
    }

    fn retry(&mut self) {
        self.connect();
    }

    fn pty_open(&mut self, agent: &str, rows: u16, cols: u16) -> Result<bool, String> {
        self.pty_close();
        let c = self.conn()?;
        let env = BTreeMap::from([("TERM".to_owned(), "xterm-256color".to_owned())]);
        let params = ExecParams {
            name: agent.into(),
            command: vec![],
            tty: true,
            rows,
            cols,
            env,
        };
        let started: ExecStarted = c
            .call::<methods::AgentExec>(&params, Some(agent))
            .map_err(say)?;
        let pty = Pty {
            screen: vt100::Parser::new(rows.max(1), cols.max(1), 1000),
            exited: None,
        };
        self.shell = Some(Shell {
            exec_id: started.exec_id,
            pty,
        });
        Ok(true)
    }

    fn pty(&self) -> Option<&Pty> {
        self.shell.as_ref().map(|s| &s.pty)
    }

    fn pty_input(&mut self, bytes: &[u8]) {
        if let (Some(c), Some(s)) = (self.conn.as_ref(), self.shell.as_ref())
            && s.pty.exited.is_none()
        {
            c.fire::<methods::ExecInput>(&ExecInputParams {
                exec_id: s.exec_id,
                data: base64::encode(bytes),
                eof: false,
            });
        }
    }

    fn pty_resize(&mut self, rows: u16, cols: u16) {
        if let Some(s) = self.shell.as_mut() {
            s.pty.screen.set_size(rows.max(1), cols.max(1));
            if let Some(c) = self.conn.as_ref() {
                c.fire::<methods::ExecResize>(&ExecResizeParams {
                    exec_id: s.exec_id,
                    rows,
                    cols,
                });
            }
        }
    }

    fn pty_close(&mut self) {
        if let Some(s) = self.shell.take()
            && s.pty.exited.is_none()
            && let Some(c) = self.conn.as_ref()
        {
            c.fire::<methods::ExecKill>(&ExecKillParams {
                exec_id: s.exec_id,
                signal: None,
            });
        }
    }

    fn git_diff(&mut self, agent: &str) -> Result<GitDiff, String> {
        let c = self.conn()?;
        c.call::<methods::AgentGitDiff>(
            &NameParams {
                name: agent.to_owned(),
            },
            Some(agent),
        )
        .map_err(say)
    }
}

#[cfg(test)]
#[path = "../../tests/fake/mod.rs"]
mod fake;

#[cfg(test)]
mod tests {
    use super::fake::{self, Fake, T0};
    use super::*;
    use crate::dash::form::{Form, Outcome};
    use crate::dash::spec::{CLI, Field};
    use crate::dash::tests::{key, render, show, typing};
    use crate::dash::theme::Theme;
    use crate::dash::view::{App, Focus};
    use cortadis_daemon_protocol::agent::{AgentSpec, SessionInfo};
    use crossterm::event::KeyCode;
    use serde_json::json;

    #[test]
    fn harness_stderr_is_diagnostics_and_crashes_are_errors() {
        assert_eq!(kind_of(OutputStream::Stderr), LogKind::Harness);
        assert_eq!(LogKind::Harness.label(), "harness");
        assert_eq!(
            classify("-- session 2 crashed with status 0").0,
            LogKind::Error
        );
        assert_eq!(
            classify("-- session 2 killed by signal 9").0,
            LogKind::Error
        );
        assert_eq!(classify("-- harness error: boom").0, LogKind::Error);
        assert_eq!(classify("-- session 2 exited").0, LogKind::System);
    }

    /// A source on the fake, and the channel its wake-ups arrive on.
    fn source(f: &Fake) -> (DaemonSource, Receiver<()>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let wake: Waker = Arc::new(move || {
            let _ = tx.lock().unwrap().send(());
        });
        let mut src = DaemonSource::new(f.socket(), wake, "@ada".into(), "api.cortadis.com".into());
        src.pinned_now = Some(T0 + 600);
        src.rebuild();
        (src, rx)
    }

    /// Waits for the daemon to wake the loop, as the main loop does, then applies.
    fn woken(src: &mut DaemonSource, rx: &Receiver<()>) {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the daemon should wake the loop");
        while rx.try_recv().is_ok() {}
        // The reader thread may still be handing over the rest of a burst.
        std::thread::sleep(Duration::from_millis(30));
        src.tick();
    }

    fn running(f: &Fake, name: &str, dir: &str) {
        let mut spec = AgentSpec::new(name, "claude-code", dir);
        spec.rooms = vec!["#eng".into()];
        let mut a = fake::info(spec);
        a.state = AgentState::Running;
        a.session = Some(serde_json::from_value::<SessionInfo>(json!({
            "id": 1, "pid": 999, "started_at": T0, "workdir": dir, "harness_session": "hs-1", "busy": true,
            "usage": {"context_used": 29000, "context_size": 1000000, "cost": 0.21, "currency": "USD", "turns": 3},
            "sandbox": {"isolation": "process", "backend": "seatbelt", "network": "allowlist"}
        }))
        .unwrap());
        f.state.lock().unwrap().agents.insert(name.into(), a);
    }

    #[test]
    fn lists_everything_the_daemon_knows() {
        let f = Fake::start();
        running(&f, "reviewer", "/work/app");
        f.state.lock().unwrap().agents.insert(
            "idle".into(),
            fake::info(AgentSpec::new("idle", "codex", "/work/idle")),
        );
        let (src, _rx) = source(&f);
        assert_eq!(src.link(), Link::Up);
        let s = src.snapshot();
        assert_eq!(
            (
                s.machine.name.as_str(),
                s.machine.daemon_version.as_str(),
                s.machine.max_running
            ),
            ("test-machine", "0.1.0-fake", 4)
        );
        let names: Vec<&str> = s.agents.iter().map(|a| a.spec.name.as_str()).collect();
        assert_eq!(names, ["idle", "reviewer"], "agent.list with all");
        let r = s.agent("reviewer").unwrap();
        assert_eq!(r.status, Status::Running);
        assert_eq!(r.sandbox.as_deref(), Some("seatbelt"));
        assert_eq!(
            r.session.as_ref().unwrap().usage,
            "29k/1M context · $0.21 · 3 turns"
        );
        assert_eq!(s.agent("idle").unwrap().status, Status::Stopped);
        assert_eq!(s.harnesses.len(), 4);
        let codex = &s.harnesses[1];
        assert!(
            !codex.ready
                && codex.token_env.as_deref() == Some("CODEX_API_KEY")
                && !codex.token_stored
        );
        assert_eq!(s.harnesses[3].version, None, "aider isn't installed");
        let d = &s.decisions[0];
        assert_eq!(
            (d.id.as_str(), d.kind, d.recommended, d.choices.len()),
            ("dec-1", DecisionKind::Permission, Some(2), 3)
        );
        assert_eq!(d.context, ["git push origin main"]);
        assert!(
            s.logs.iter().any(|l| l.agent == "reviewer"
                && l.kind == LogKind::System
                && l.text == "session 1 started"),
            "history from agent.logs (transcripts)"
        );
    }

    #[test]
    fn creates_and_updates_through_the_form() {
        let f = Fake::start();
        let (mut src, _rx) = source(&f);
        let mut form = Form::create(src.snapshot());
        let set =
            |form: &mut Form, path: &str, v: &str| form.draft.set(Field::by_path(path).unwrap(), v);
        set(&mut form, "name", "scratch");
        set(&mut form, "dir", "/tmp/scratch");
        set(&mut form, "isolation", "none");
        form.draft
            .list_mut(Field::by_path("rooms").unwrap())
            .push("#eng".into());
        let Outcome::Save(action, cmd) = form.save() else {
            panic!("the form should be valid: {:?}", form.validate().err())
        };
        assert_eq!(
            cmd,
            format!(
                "{CLI} agent create scratch --harness claude-code --dir /tmp/scratch --room '#eng' --isolation none"
            )
        );
        src.act(&action).unwrap();
        let made = f.state.lock().unwrap().agents["scratch"].spec.clone();
        assert_eq!(
            (
                made.dir.as_str(),
                made.isolation.as_str(),
                made.rooms.clone()
            ),
            ("/tmp/scratch", "none", vec!["#eng".to_owned()])
        );
        assert!(
            src.snapshot().agent("scratch").is_some(),
            "shown at once, before the event"
        );

        let mut form = Form::edit(src.snapshot(), &made);
        set(&mut form, "limits.cpus", "1.5");
        set(&mut form, "idle_timeout_secs", "");
        form.draft
            .list_mut(Field::by_path("rooms").unwrap())
            .clear();
        let Outcome::Save(action, cmd) = form.save() else {
            panic!("expected an update")
        };
        assert_eq!(
            cmd,
            format!("{CLI} agent update scratch --room-rm '#eng' --idle-timeout 0 --cpus 1.5")
        );
        src.act(&action).unwrap();
        let s = f.state.lock().unwrap().agents["scratch"].spec.clone();
        assert_eq!(
            (s.limits.cpus, s.idle_timeout_secs, s.rooms.len()),
            (1.5, 0, 0)
        );

        // The daemon's refusals come back as a sentence with what to do.
        let err = src.act(&Action::Create(made)).unwrap_err();
        assert!(
            err.contains("already exists") && err.contains(&format!("{CLI} agent update")),
            "{err}"
        );
        src.act(&Action::Remove("scratch".into())).unwrap();
        assert!(f.state.lock().unwrap().agents.is_empty());
    }

    #[test]
    fn answers_decisions_and_stores_tokens() {
        let f = Fake::start();
        running(&f, "reviewer", "/work/app");
        let (mut src, _rx) = source(&f);
        // `y` on a permission picks its allow option.
        src.act(&Action::Approve("dec-1".into())).unwrap();
        assert!(f.state.lock().unwrap().decided);
        assert!(src.snapshot().decisions.is_empty());
        let err = src
            .act(&Action::Decide("dec-1".into(), "reject".into()))
            .unwrap_err();
        assert!(err.contains("already decided"), "{err}");

        src.act(&Action::Login("codex".into(), "sk-test".into()))
            .unwrap();
        assert_eq!(
            f.state.lock().unwrap().last_token.as_deref(),
            Some("sk-test")
        );
        assert!(src.snapshot().harnesses[1].token_stored);
        src.act(&Action::DisableHarness("codex".into())).unwrap();
        assert!(!src.snapshot().harnesses[1].enabled);
    }

    #[test]
    fn daemon_events_wake_the_loop_and_update_the_screen() {
        let f = Fake::start();
        running(&f, "reviewer", "/work/app");
        let (mut src, rx) = source(&f);
        assert_eq!(
            src.next_tick(),
            None,
            "connected: no timer, it sleeps until an event"
        );
        assert_eq!(f.subscribers(), 1);
        let out = |stream, line: &str, partial| Event::SessionOutput {
            name: "reviewer".into(),
            session: Some(1),
            stream,
            line: line.into(),
            partial,
        };

        f.emit(out(OutputStream::Agent, "hel", true));
        f.emit(out(OutputStream::Agent, "lo wor", true));
        woken(&mut src, &rx);
        let last = src.snapshot().logs.last().unwrap().clone();
        assert_eq!(
            (last.kind, last.text.as_str(), last.partial),
            (LogKind::Output, "hello wor", true)
        );
        f.emit(out(OutputStream::Thought, "thinking it over", false));
        f.emit(out(OutputStream::Agent, "hello world", false));
        f.emit(out(
            OutputStream::Tool,
            "Write notes.txt [edit] pending",
            false,
        ));
        woken(&mut src, &rx);
        let tail: Vec<(LogKind, String, bool)> = src
            .snapshot()
            .logs
            .iter()
            .rev()
            .take(3)
            .map(|l| (l.kind, l.text.clone(), l.partial))
            .collect();
        assert_eq!(
            tail,
            [
                (
                    LogKind::Tool,
                    "Write notes.txt [edit] pending".into(),
                    false
                ),
                (LogKind::Thought, "thinking it over".into(), false),
                (LogKind::Output, "hello world".into(), false),
            ],
            "the full line replaced the pieces"
        );

        let mut d = fake::decision();
        d.id = "dec-2".into();
        d.kind = proto_decision::DecisionKind::Question;
        d.allow_text = true;
        f.emit(Event::DecisionRequested { decision: d });
        woken(&mut src, &rx);
        assert_eq!(src.snapshot().decisions.len(), 2);
        assert_eq!(
            src.snapshot().decisions[1].free_text.as_deref(),
            Some("Something else")
        );
        src.act(&Action::DecideText("dec-2".into(), "use staging".into()))
            .unwrap();
        woken(&mut src, &rx); // DecisionResolved
        assert_eq!(src.snapshot().decisions.len(), 1);

        // Another client stops the agent: the event updates this screen.
        let (mut other, _orx) = source(&f);
        other.act(&Action::Stop("reviewer".into())).unwrap();
        woken(&mut src, &rx);
        assert_eq!(
            src.snapshot().agent("reviewer").unwrap().status,
            Status::Stopped
        );
    }

    #[test]
    fn says_when_the_daemon_is_not_running_and_retries_on_a_timer() {
        let dir = std::env::temp_dir().join(format!("cortadis-nodaemon-{}", std::process::id()));
        let (tx, _rx) = mpsc::channel::<()>();
        let tx = Mutex::new(tx);
        let wake: Waker = Arc::new(move || {
            let _ = tx.lock().unwrap().send(());
        });
        let mut src = DaemonSource::new(dir.join("daemon.sock"), wake, "@ada".into(), "api".into());
        let Link::Down { reason, retry_in } = src.link() else {
            panic!("should be down")
        };
        assert!(reason.contains("not running"), "{reason}");
        assert!(retry_in.is_some_and(|d| d <= Duration::from_secs(1)));
        assert!(
            src.next_tick().is_some_and(|d| d <= Duration::from_secs(1)),
            "a timer, not a busy loop"
        );
        src.retry();
        let Link::Down { retry_in, .. } = src.link() else {
            panic!()
        };
        assert!(
            retry_in.is_some_and(|d| d > Duration::from_secs(1)),
            "backs off"
        );

        let mut app = App::new(Box::new(src), Theme::DARK);
        let rows = render(&mut app, 100, 30);
        show("no-daemon", &rows);
        let all = rows.join("\n");
        assert!(all.contains("The Cortadis daemon isn't running"));
        assert!(all.contains(&format!("$ {CLI} daemon install")));
        assert!(all.contains(&format!("$ {} &", crate::daemon::DAEMON)));
        assert!(all.contains("r retry now"));
    }

    /// `woken`, for a source inside the app.
    fn woken_app(app: &mut App, rx: &Receiver<()>) {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the daemon should wake the loop");
        while rx.try_recv().is_ok() {}
        std::thread::sleep(Duration::from_millis(30));
        app.src.tick();
    }

    #[test]
    fn questions_and_plans_in_the_decisions_overlay() {
        let f = Fake::start();
        running(&f, "reviewer", "/work/app");
        let (src, rx) = source(&f);
        let mut app = App::new(Box::new(src), Theme::DARK);
        f.emit(Event::DecisionRequested {
            decision: fake::question(),
        });
        woken_app(&mut app, &rx);
        let mut plan = fake::plan();
        plan.context.detail = Some(
            (1..=40)
                .map(|i| {
                    format!(
                        "{i}. step number {i} of the plan, which is long enough to wrap on a narrow screen"
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
        );
        f.emit(Event::DecisionRequested { decision: plan });
        woken_app(&mut app, &rx);

        let s = app.src.snapshot();
        let q = &s.decisions[1];
        assert_eq!(
            (q.kind, q.recommended, q.free_text.as_deref()),
            (DecisionKind::Question, Some(0), Some("Something else"))
        );
        let p = &s.decisions[2];
        let values: Vec<&str> = p.choices.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(values, ["yes", "no"], "changes is the free-text button");
        assert_eq!(p.free_text.as_deref(), Some("Request changes"));

        // The question: its options as buttons, the recommended one marked.
        key(&mut app, KeyCode::Char('d'));
        key(&mut app, KeyCode::Down);
        let rows = render(&mut app, 120, 36);
        show("decide-question", &rows);
        let all = rows.join("\n");
        assert!(all.contains("Which database should we use?"), "{all}");
        assert!(
            all.contains("1 Postgres (Recommended) · recommended")
                && all.contains("2 SQLite")
                && all.contains("3 Something else…"),
            "{all}"
        );

        // The plan: wrapped, scrolls, and y approves it.
        key(&mut app, KeyCode::Down);
        let rows = render(&mut app, 120, 36);
        show("decide-plan", &rows);
        let all = rows.join("\n");
        assert!(
            all.contains("Approve this plan?") && all.contains("┃ 1. step number 1"),
            "{all}"
        );
        assert!(all.contains("more lines below · pgup/pgdn"), "{all}");
        assert!(
            all.contains("1 Yes, go ahead")
                && all.contains("3 Request changes…")
                && !all.contains("Change it"),
            "{all}"
        );
        assert!(!all.contains("┃ 30. step"), "{all}");
        for _ in 0..20 {
            key(&mut app, KeyCode::PageDown);
            let _ = render(&mut app, 120, 36);
        }
        let all = render(&mut app, 120, 36).join("\n");
        assert!(
            all.contains("┃ 40. step") && all.contains("above · end"),
            "{all}"
        );
        assert!(!all.contains("┃ 1. step number 1 "), "{all}");
        key(&mut app, KeyCode::Char('y'));
        woken_app(&mut app, &rx);
        assert_eq!(
            app.src.snapshot().decisions.len(),
            2,
            "the plan was answered"
        );
    }

    #[test]
    fn sandbox_shell_is_a_real_terminal() {
        let f = Fake::start();
        running(&f, "reviewer", "/work/app");
        let (src, rx) = source(&f);
        let mut app = App::new(Box::new(src), Theme::DARK);
        let _ = render(&mut app, 120, 36);
        key(&mut app, KeyCode::Char('x'));
        assert_eq!(app.focus, Focus::Shell);
        assert!(app.shell.as_ref().is_some_and(|s| s.pty));
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        app.src.tick();
        let rows = render(&mut app, 120, 36);
        let all = rows.join("\n");
        assert!(
            all.contains("reviewer$") && !all.contains("DEMO"),
            "the PTY's prompt, drawn from its screen"
        );
        typing(&mut app, "ls");
        key(&mut app, KeyCode::Enter);
        crate::dash::tests::ctrl(&mut app, 'c');
        assert!(!app.quit, "ctrl+c goes to the shell");
        std::thread::sleep(Duration::from_millis(100));
        let st = f.state.lock().unwrap();
        assert_eq!(st.exec_input, b"ls\r\x03");
        assert!(
            st.exec_size.is_some_and(|(r, c)| r > 4 && c > 20),
            "sized to the pane: {:?}",
            st.exec_size
        );
    }

    #[test]
    fn other_machines_agents_are_dimmed_and_run_here_moves_them() {
        let f = Fake::start();
        running(&f, "reviewer", "/work/app");
        {
            let mut s = f.state.lock().unwrap();
            s.remote.push(fake::remote("nightly", Some("studio")));
            s.remote.push(fake::remote("helper", None));
        }
        let (src, rx) = source(&f);
        let others: Vec<(String, String)> = src
            .snapshot()
            .others
            .iter()
            .map(|o| (o.name.clone(), o.place()))
            .collect();
        assert_eq!(
            others,
            [
                ("nightly".into(), "on studio".into()),
                ("helper".into(), "Cortadis only".into())
            ]
        );
        let mut app = App::new(Box::new(src), Theme::DARK);
        let rows = render(&mut app, 120, 36).join("\n");
        assert!(
            rows.contains("nightly")
                && rows.contains("on studio")
                && rows.contains("Cortadis only"),
            "{rows}"
        );

        // Select nightly (after this machine's reviewer): its panel offers run here.
        key(&mut app, KeyCode::Down);
        let rows = render(&mut app, 120, 36).join("\n");
        assert!(
            rows.contains("Runs on studio, not on this machine."),
            "{rows}"
        );
        assert!(rows.contains("@ada/nightly"), "{rows}");

        // Enter asks first, then opens the form with the name fixed; saving moves it here.
        key(&mut app, KeyCode::Enter);
        let rows = render(&mut app, 120, 36).join("\n");
        assert!(
            rows.contains("It moves from studio to this machine"),
            "{rows}"
        );
        key(&mut app, KeyCode::Enter);
        let crate::dash::view::Overlay::Form(form) = &mut app.overlay else {
            panic!("the form should be open")
        };
        assert!(form.move_here);
        assert_eq!(form.title(), "Run nightly here");
        form.draft
            .set(Field::by_path("dir").unwrap(), "/work/nightly");
        let Outcome::Save(action, cmd) = form.save() else {
            panic!("the form should be valid: {:?}", form.validate().err())
        };
        assert!(cmd.ends_with(" --move"), "{cmd}");
        assert!(matches!(*action, Action::CreateHere(_)));
        app.overlay = crate::dash::view::Overlay::None;
        app.src.act(&action).unwrap();
        assert!(
            f.state.lock().unwrap().agents.contains_key("nightly"),
            "created here with move_here"
        );
        assert!(
            f.state
                .lock()
                .unwrap()
                .remote
                .iter()
                .all(|e| e.name != "nightly")
        );
        assert!(app.src.snapshot().agent("nightly").is_some());
        assert!(
            app.src
                .snapshot()
                .others
                .iter()
                .all(|o| o.name != "nightly")
        );

        // Removed here: it is listed again as one of the others (its Cortadis agent stays).
        app.src.act(&Action::Remove("nightly".into())).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the removal event");
        std::thread::sleep(Duration::from_millis(30));
        app.src.tick();
        assert!(
            app.src
                .snapshot()
                .others
                .iter()
                .any(|o| o.name == "nightly" && o.machine.is_none())
        );
    }

    #[test]
    fn wired_screen_snapshot() {
        let f = Fake::start();
        running(&f, "reviewer", "/work/app");
        let mut idle = AgentSpec::new("docs", "codex", "/work/docs");
        idle.isolation = cortadis_daemon_protocol::agent::Isolation::Vm;
        f.state
            .lock()
            .unwrap()
            .agents
            .insert("docs".into(), fake::info(idle));
        let (mut src, _rx) = source(&f);
        // One snapshot for every platform and both builds.
        src.os = "test-os · test-arch".into();
        src.rebuild();
        let mut app = App::new(Box::new(src), Theme::DARK);
        key(&mut app, KeyCode::Down); // reviewer, running
        let rows = render(&mut app, 120, 36);
        show("wired", &rows);
        let text = (rows.join("\n") + "\n").replace(&format!("{CLI} "), "cortadis ");
        assert!(
            text.contains("signed in as @ada on cortadis.test") && text.contains("connected"),
            "{text}"
        );
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots/tui_wired.txt");
        if std::env::var_os("UPDATE_SNAPSHOTS").is_some() || !path.exists() {
            assert!(
                std::env::var_os("CI").is_none() || std::env::var_os("UPDATE_SNAPSHOTS").is_some(),
                "missing snapshot tui_wired in CI"
            );
            std::fs::write(&path, &text).unwrap();
            return;
        }
        let want = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text, want,
            "the wired screen changed; rerun with UPDATE_SNAPSHOTS=1 if that is intended"
        );
    }

    #[test]
    fn signed_out_header_and_banner() {
        let f = Fake::start();
        f.state.lock().unwrap().signed_out = true;
        let (mut src, _rx) = source(&f);
        src.os = "test-os · test-arch".into();
        src.rebuild();
        let snap = src.snapshot();
        let msg = format!(
            "your sign-in expired, run {} login",
            cortadis_daemon_protocol::FLAVOR.cli_bin
        );
        assert_eq!(snap.machine.signed_out.as_deref(), Some(msg.as_str()));
        assert_eq!(snap.machine.link, "signed out");
        let mut app = App::new(Box::new(src), Theme::DARK);
        let rows = render(&mut app, 120, 36);
        let all = rows.join("\n");
        assert!(all.contains(&msg), "{all}");
        assert!(all.contains("L login"), "{all}");
        key(&mut app, KeyCode::Char('L'));
        assert!(app.start_login);
    }
}
