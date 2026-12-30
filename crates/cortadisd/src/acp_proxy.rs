//! `cortadisd acp`: the daemon as an ACP agent for editors (#8).
//!
//! Zed, T3 Code and other ACP clients launch `cortadisd acp` as a custom
//! agent server. It speaks ACP on stdio and is a client of the running
//! daemon's socket; it shows the user's running agents and attaches to
//! their live sessions. It never creates, runs, stops or removes an agent.
//!
//! Mapping:
//!
//! - `initialize`: `loadSession`, `session/list`, and image prompts when
//!   every running agent's harness takes images.
//! - `session/list`: one session per running agent; its id is the agent's
//!   name. `session/load` attaches to that agent and replays its recent
//!   updates, then streams.
//! - `session/new`: attaches to a running agent (the one whose folder is
//!   the client's cwd, else the first by name). Every session has an
//!   `agent` config option (category `model`, so Zed and T3 Code show it in
//!   their model picker) listing the running agents; picking another
//!   attaches the thread to it.
//! - `session/prompt`: `agent.send` as the driver; answers when that turn
//!   ends. A watcher's prompt is refused; `/take-over` makes it the driver
//!   and `/release` makes the driver a watcher again.
//! - `available_commands_update`: ours (`/take-over`, `/release`) plus the
//!   harness's own, which go to the harness as prompts. A harness command
//!   named like one of ours is offered as `<harness>:<name>` and sent to the
//!   harness as `/<name>`.
//! - `session/update`: the agent's ACP updates (`AcpUpdate` events),
//!   including prompts from rooms and other clients as user messages.
//! - `session/request_permission`: the agent's decisions, offered to the
//!   driving client; its answer goes to `decision.answer` (first answer
//!   wins wherever it comes from; a request answered elsewhere gets
//!   `$/cancel_request`).
//! - `elicitation/create`: questions and plans, to a client with form
//!   elicitation: a form with the options (`answer`) and, when the decision
//!   takes text, a free-text field (`text`; a plan's changes). A client
//!   without it gets them as `session/request_permission` with the options
//!   (no text: a plan's `changes` and free-text questions are left to the
//!   other paths, and the thread is told about the latter).
//! - `session/cancel`: `agent.cancel`.
//!
//! Each ACP session has its own daemon connection, so closing it (or the
//! editor) detaches and releases the driver lock; the agent keeps running.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use cortadis_daemon_protocol::FLAVOR;
use cortadis_daemon_protocol::agent::{AgentInfo, AgentState, ListParams, NameParams};
use cortadis_daemon_protocol::attach::{
    AttachParams, AttachResult, Attachment, DetachParams, Role, SendResult,
};
use cortadis_daemon_protocol::decision::{
    Decision, DecisionAnswerParams, DecisionKind, DecisionListParams, plan,
};
use cortadis_daemon_protocol::events::{Event, EventNotification};
use cortadis_daemon_protocol::handshake::HelloParams;
use cortadis_daemon_protocol::harness::{HarnessInfo, HarnessListParams};
use cortadis_daemon_protocol::methods::{self, Method};
use cortadis_daemon_protocol::paths::Paths;
use cortadis_daemon_protocol::rpc::codes;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::acp::{AcpError, Incoming, Peer, Reply};

const CALL: Duration = Duration::from_secs(30);

/// ACP error codes.
const INVALID_PARAMS: i64 = -32602;
const NOT_FOUND: i64 = -32002;
const INTERNAL: i64 = -32603;

pub fn main() -> ExitCode {
    let Some(paths) = Paths::from_env() else {
        eprintln!(
            "{}: cannot find a home directory; set CORTADIS_HOME",
            FLAVOR.daemon_bin
        );
        return ExitCode::FAILURE;
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("{}: runtime: {e}", FLAVOR.daemon_bin);
            return ExitCode::FAILURE;
        }
    };
    rt.block_on(run(paths.socket));
    ExitCode::SUCCESS
}

enum Msg {
    Editor(Incoming),
    EditorClosed,
    Daemon {
        sid: String,
        generation: u64,
        msg: Incoming,
    },
    DaemonClosed {
        sid: String,
        generation: u64,
    },
    Permission {
        sid: String,
        decision: String,
        /// Offered as a form (elicitation), not a permission request.
        form: Option<DecisionKind>,
        reply: Reply,
    },
}

/// One ACP session: a thread in the editor.
struct Sess {
    agent: Option<String>,
    /// The attached agent's harness: the namespace for its commands that
    /// collide with ours.
    harness: String,
    /// The harness's own slash commands (its last `available_commands_update`).
    harness_commands: Vec<Value>,
    conn: Option<Arc<Peer>>,
    generation: u64,
    attachment: u64,
    role: Role,
    driver: Option<Attachment>,
    /// Turns this session started; their prompt echoes are not forwarded.
    mine: HashSet<u64>,
    /// The editor's `session/prompt` waiting for its turn to end.
    pending: Option<(Value, u64)>,
    /// Decisions offered to the editor: decision id to request id.
    offered: HashMap<String, u64>,
}

struct Proxy {
    editor: Arc<Peer>,
    tx: mpsc::UnboundedSender<Msg>,
    socket: PathBuf,
    client: String,
    /// The client takes form elicitations.
    forms: bool,
    harness_names: HashMap<String, String>,
    sessions: HashMap<String, Sess>,
    next: u64,
}

async fn run(socket: PathBuf) {
    let (editor, mut incoming) = Peer::start(tokio::io::stdout(), tokio::io::stdin());
    let (tx, mut rx) = mpsc::unbounded_channel();
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            while let Some(m) = incoming.recv().await {
                if tx.send(Msg::Editor(m)).is_err() {
                    return;
                }
            }
            let _ = tx.send(Msg::EditorClosed);
        });
    }
    let mut p = Proxy {
        editor,
        tx,
        socket,
        client: "ACP client".into(),
        forms: false,
        harness_names: HashMap::new(),
        sessions: HashMap::new(),
        next: 1,
    };
    while let Some(m) = rx.recv().await {
        match m {
            Msg::Editor(Incoming::Request { id, method, params }) => {
                p.request(id, &method, params).await
            }
            Msg::Editor(Incoming::Notification { method, params }) => {
                p.notification(&method, params).await
            }
            Msg::Editor(Incoming::Noise(_)) => {}
            Msg::EditorClosed => break,
            Msg::Daemon {
                sid,
                generation,
                msg,
            } => p.daemon(&sid, generation, msg).await,
            Msg::DaemonClosed { sid, generation } => p.daemon_closed(&sid, generation),
            Msg::Permission {
                sid,
                decision,
                form,
                reply,
            } => p.permission_answer(&sid, &decision, form, reply).await,
        }
    }
    // Dropping the sessions closes their daemon connections: detached,
    // the agents keep running.
}

/// Connect to the daemon and say hello.
async fn connect(
    socket: &PathBuf,
    client: &str,
) -> Result<(Arc<Peer>, mpsc::Receiver<Incoming>), String> {
    let stream = tokio::net::UnixStream::connect(socket).await.map_err(|_| {
        format!(
            "The Cortadis daemon is not running. Start it with `{} daemon install`.",
            FLAVOR.cli_bin
        )
    })?;
    let (r, w) = stream.into_split();
    let (peer, rx) = Peer::start(w, r);
    let hello = HelloParams::new(format!(
        "{} acp {} ({client})",
        FLAVOR.daemon_bin,
        crate::api::VERSION
    ));
    let _: Value = peer
        .call(methods::Hello::NAME, &hello, CALL)
        .await
        .map_err(|e| format!("daemon: {}", e.message))?;
    Ok((peer, rx))
}

async fn call<M: Method>(peer: &Peer, p: &M::Params) -> Result<M::Result, AcpError> {
    peer.call(M::NAME, p, CALL).await
}

fn text_of(prompt: &Value) -> String {
    prompt
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

fn empty_message() -> String {
    format!(
        "No agents running. Start one with `{} run <name>`.",
        FLAVOR.cli_bin
    )
}

const TAKE_OVER: &str = "take-over";
const RELEASE: &str = "release";
/// Command names the proxy handles itself.
const OURS: &[&str] = &[TAKE_OVER, "takeover", RELEASE];

/// The editor's command list: ours, then the harness's, renamed to
/// `<harness>:<name>` where a name is one of ours.
fn command_list(harness: &str, theirs: &[Value]) -> Vec<Value> {
    let mut list = vec![
        json!({"name": TAKE_OVER, "description": "Drive this agent; the client driving it now starts watching"}),
        json!({"name": RELEASE, "description": "Stop driving this agent and keep watching it"}),
    ];
    for c in theirs {
        let Some(name) = c.get("name").and_then(Value::as_str) else {
            continue;
        };
        let mut c = c.clone();
        if OURS.contains(&name) {
            c["name"] = json!(format!("{harness}:{name}"));
        }
        list.push(c);
    }
    list
}

/// `/<harness>:<name> ...` back to `/<name> ...` for the harness.
fn unnamespace(harness: &str, prompt: &mut Value) {
    let prefix = format!("/{harness}:");
    let Some(first) = prompt.as_array_mut().and_then(|a| {
        a.iter_mut()
            .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
    }) else {
        return;
    };
    if let Some(t) = first.get("text").and_then(Value::as_str)
        && let Some(rest) = t.trim_start().strip_prefix(&prefix)
    {
        first["text"] = json!(format!("/{rest}"));
    }
}

impl Proxy {
    fn via(&self) -> String {
        format!("acp:{}", self.client)
    }

    /// Running agents, sorted by name.
    async fn running(&mut self) -> Result<Vec<AgentInfo>, String> {
        let (peer, _rx) = connect(&self.socket, &self.client).await?;
        if self.harness_names.is_empty()
            && let Ok(list) =
                call::<methods::HarnessList>(&peer, &HarnessListParams::default()).await
        {
            let list: Vec<HarnessInfo> = list;
            self.harness_names = list.into_iter().map(|h| (h.name, h.display_name)).collect();
        }
        let mut agents = call::<methods::AgentList>(&peer, &ListParams { all: false })
            .await
            .map_err(|e| e.message)?;
        agents.retain(|a| a.state == AgentState::Running);
        agents.sort_by(|a, b| a.spec.name.cmp(&b.spec.name));
        Ok(agents)
    }

    fn label(&self, a: &AgentInfo) -> String {
        let h = self
            .harness_names
            .get(&a.spec.harness)
            .cloned()
            .unwrap_or_else(|| a.spec.harness.clone());
        format!("{} ({h})", a.spec.name)
    }

    fn update(&self, sid: &str, update: Value) {
        self.editor.notify(
            "session/update",
            &json!({"sessionId": sid, "update": update}),
        );
    }

    fn say(&self, sid: &str, text: &str) {
        self.update(
            sid,
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": format!("{text}\n\n")}}),
        );
    }

    fn commands(&self, sid: &str) {
        let list = self
            .sessions
            .get(sid)
            .map(|s| command_list(&s.harness, &s.harness_commands))
            .unwrap_or_else(|| command_list("", &[]));
        self.update(
            sid,
            json!({"sessionUpdate": "available_commands_update", "availableCommands": list}),
        );
    }

    /// An update from the agent: its commands are merged with ours, the
    /// rest goes to the editor as it is.
    fn relay(&mut self, sid: &str, update: Value) {
        if update.get("sessionUpdate").and_then(Value::as_str) == Some("available_commands_update")
        {
            let cmds = update
                .get("availableCommands")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if let Some(s) = self.sessions.get_mut(sid) {
                s.harness_commands = cmds;
            }
            return self.commands(sid);
        }
        self.update(sid, update);
    }

    /// The `agent` config option: the running agents (plus the attached one).
    async fn config_options(&mut self, current: Option<&str>) -> Value {
        let agents = self.running().await.unwrap_or_default();
        let mut options: Vec<Value> = agents
            .iter()
            .map(|a| {
                json!({
                    "value": a.spec.name,
                    "name": self.label(a),
                    "description": a.session.as_ref().map(|s| s.workdir.clone()).unwrap_or_else(|| a.spec.dir.clone()),
                })
            })
            .collect();
        let Some(current) = current.or_else(|| agents.first().map(|a| a.spec.name.as_str())) else {
            return json!([]);
        };
        if !agents.iter().any(|a| a.spec.name == current) {
            options.push(json!({"value": current, "name": format!("{current} (not running)")}));
        }
        json!([{
            "id": "agent",
            "name": "Agent",
            "description": "The running Cortadis agent this thread is attached to",
            "category": "model",
            "type": "select",
            "currentValue": current,
            "options": options,
        }])
    }

    async fn request(&mut self, id: Value, method: &str, params: Value) {
        let res = match method {
            "initialize" => self.initialize(params).await,
            "authenticate" => Ok(json!({})),
            "session/list" => self.list().await,
            "session/new" => return self.new_session(id, params).await,
            "session/load" => return self.load(id, params).await,
            "session/set_config_option" => self.set_config(params).await,
            "session/prompt" => return self.prompt(id, params).await,
            other => Err((-32601, format!("method not found: {other}"))),
        };
        match res {
            Ok(v) => self.editor.respond(id, v),
            Err((code, msg)) => self.editor.respond_error(id, code, &msg),
        }
    }

    async fn notification(&mut self, method: &str, params: Value) {
        if method != "session/cancel" {
            return;
        }
        let Some(sid) = params.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        let Some(s) = self.sessions.get(sid) else {
            return;
        };
        if s.pending.is_none() || s.role != Role::Driver {
            return;
        }
        if let (Some(conn), Some(agent)) = (&s.conn, &s.agent)
            && let Err(e) = call::<methods::AgentCancel>(
                conn,
                &NameParams {
                    name: agent.clone(),
                },
            )
            .await
        {
            eprintln!("cancel {agent}: {}", e.message);
        }
    }

    async fn initialize(&mut self, params: Value) -> Result<Value, (i64, String)> {
        if let Some(info) = params.get("clientInfo")
            && let Some(n) = info
                .get("title")
                .or_else(|| info.get("name"))
                .and_then(Value::as_str)
        {
            self.client = n.to_string();
        }
        self.forms = params
            .pointer("/clientCapabilities/elicitation/form")
            .is_some_and(|f| !f.is_null());
        let agents = self.running().await.unwrap_or_default();
        let image = !agents.is_empty()
            && agents.iter().all(|a| {
                a.session
                    .as_ref()
                    .and_then(|s| s.capabilities.as_ref())
                    .is_some_and(|c| c.images)
            });
        Ok(json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {"image": image, "audio": false, "embeddedContext": false},
                "sessionCapabilities": {"list": {}},
            },
            "agentInfo": {"name": "cortadis", "title": "Cortadis", "version": crate::api::VERSION},
            "authMethods": [],
        }))
    }

    async fn list(&mut self) -> Result<Value, (i64, String)> {
        // Every running agent, whatever the client's cwd: any of them can
        // be attached from any project.
        let agents = self.running().await.map_err(|e| (INTERNAL, e))?;
        let sessions: Vec<Value> = agents
            .iter()
            .map(|a| {
                let s = a.session.as_ref();
                json!({
                    "sessionId": a.spec.name,
                    "cwd": s.map(|s| s.workdir.clone()).unwrap_or_else(|| a.spec.dir.clone()),
                    "title": self.label(a),
                    "updatedAt": s.map(|s| iso8601(s.started_at)),
                })
            })
            .collect();
        Ok(json!({"sessions": sessions}))
    }

    async fn new_session(&mut self, id: Value, params: Value) {
        let cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let (agent, note) = match self.running().await {
            Ok(agents) => {
                let pick = agents
                    .iter()
                    .find(|a| {
                        a.spec.dir == cwd || a.session.as_ref().is_some_and(|s| s.workdir == cwd)
                    })
                    .or_else(|| agents.first())
                    .map(|a| a.spec.name.clone());
                (pick, None)
            }
            Err(e) => (None, Some(e)),
        };
        let n = self.next;
        self.next += 1;
        let sid = format!("{}~{n}", agent.as_deref().unwrap_or("cortadis"));
        self.sessions.insert(sid.clone(), self.blank());
        let attached = match &agent {
            Some(a) => match self.attach(&sid, a, false).await {
                Ok(r) => Some(r),
                Err(e) => {
                    self.editor.respond_error(id, INTERNAL, &e);
                    self.sessions.remove(&sid);
                    return;
                }
            },
            None => None,
        };
        let options = self.config_options(agent.as_deref()).await;
        self.editor
            .respond(id, json!({"sessionId": sid, "configOptions": options}));
        self.commands(&sid);
        match attached {
            Some(r) => self.after_attach(&sid, r),
            None => self.say(&sid, &note.unwrap_or_else(empty_message)),
        }
    }

    async fn load(&mut self, id: Value, params: Value) {
        let Some(sid) = params.get("sessionId").and_then(Value::as_str) else {
            return self
                .editor
                .respond_error(id, INVALID_PARAMS, "sessionId is required");
        };
        let sid = sid.to_string();
        let name = sid.split('~').next().unwrap_or_default().to_string();
        self.sessions.remove(&sid);
        self.sessions.insert(sid.clone(), self.blank());
        match self.attach(&sid, &name, false).await {
            Ok(r) => {
                // Replay first, then answer (ACP session/load).
                for u in &r.history {
                    self.relay(&sid, u.clone());
                }
                let options = self.config_options(Some(&name)).await;
                self.editor.respond(id, json!({"configOptions": options}));
                self.commands(&sid);
                self.after_attach_status(&sid, &r);
            }
            Err(e) => {
                self.sessions.remove(&sid);
                self.editor.respond_error(id, NOT_FOUND, &e);
            }
        }
    }

    fn blank(&self) -> Sess {
        Sess {
            agent: None,
            harness: String::new(),
            harness_commands: Vec::new(),
            conn: None,
            generation: 0,
            attachment: 0,
            role: Role::Watcher,
            driver: None,
            mine: HashSet::new(),
            pending: None,
            offered: HashMap::new(),
        }
    }

    /// Attach session `sid` to `name` on a new daemon connection.
    async fn attach(
        &mut self,
        sid: &str,
        name: &str,
        take_over: bool,
    ) -> Result<AttachResult, String> {
        let (conn, mut rx) = connect(&self.socket, &self.client).await?;
        let r: AttachResult = call::<methods::AgentAttach>(
            &conn,
            &AttachParams {
                name: name.to_string(),
                client: self.client.clone(),
                take_over,
                history: true,
            },
        )
        .await
        .map_err(|e| e.message)?;
        let generation = self.next;
        self.next += 1;
        let tx = self.tx.clone();
        let fsid = sid.to_string();
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                let m = Msg::Daemon {
                    sid: fsid.clone(),
                    generation,
                    msg,
                };
                if tx.send(m).is_err() {
                    return;
                }
            }
            let _ = tx.send(Msg::DaemonClosed {
                sid: fsid,
                generation,
            });
        });
        if let Some(s) = self.sessions.get_mut(sid) {
            s.agent = Some(name.to_string());
            s.harness = r.agent.spec.harness.clone();
            s.harness_commands.clear();
            s.conn = Some(conn);
            s.generation = generation;
            s.attachment = r.attachment;
            s.role = r.role;
            s.driver = r.driver.clone();
            s.offered.clear();
        }
        Ok(r)
    }

    /// After `session/new` or an agent switch: replay, then say who drives.
    fn after_attach(&mut self, sid: &str, r: AttachResult) {
        for u in &r.history {
            self.relay(sid, u.clone());
        }
        self.after_attach_status(sid, &r);
    }

    fn after_attach_status(&mut self, sid: &str, r: &AttachResult) {
        let name = &r.agent.spec.name;
        if r.agent.state != AgentState::Running {
            self.say(
                sid,
                &format!(
                    "{name} is not running. Start it with `{} run {name}`.",
                    FLAVOR.cli_bin
                ),
            );
        }
        match (r.role, &r.driver) {
            (Role::Watcher, Some(d)) => self.say(sid, &watching(name, &d.client)),
            (Role::Driver, _) => {
                let sid = sid.to_string();
                let name = name.clone();
                // Decisions already waiting go to the new driver.
                let tx = self.tx.clone();
                if let Some(s) = self.sessions.get(&sid)
                    && let Some(conn) = s.conn.clone()
                {
                    let generation = s.generation;
                    tokio::spawn(offer_waiting(conn, name, sid, generation, tx));
                }
            }
            _ => {}
        }
    }

    async fn set_config(&mut self, params: Value) -> Result<Value, (i64, String)> {
        let sid = params
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or((INVALID_PARAMS, "sessionId is required".to_string()))?
            .to_string();
        let config = params.get("configId").and_then(Value::as_str);
        let value = params.get("value").and_then(Value::as_str);
        let (Some("agent"), Some(value)) = (config, value) else {
            return Err((INVALID_PARAMS, "unknown config option".into()));
        };
        let s = self
            .sessions
            .get_mut(&sid)
            .ok_or((NOT_FOUND, format!("no session {sid}")))?;
        if s.pending.is_some() {
            return Err((
                INVALID_PARAMS,
                "wait for the running turn to end before switching agents".into(),
            ));
        }
        if s.agent.as_deref() != Some(value) {
            // Closing the old connection detaches from the old agent.
            s.conn = None;
            s.mine.clear();
            let value = value.to_string();
            let r = self
                .attach(&sid, &value, false)
                .await
                .map_err(|e| (NOT_FOUND, e))?;
            self.after_attach(&sid, r);
            // The new agent's harness commands (none until it sends them).
            self.commands(&sid);
        }
        let current = self.sessions.get(&sid).and_then(|s| s.agent.clone());
        Ok(json!({"configOptions": self.config_options(current.as_deref()).await}))
    }

    async fn prompt(&mut self, id: Value, params: Value) {
        let Some(sid) = params.get("sessionId").and_then(Value::as_str) else {
            return self
                .editor
                .respond_error(id, INVALID_PARAMS, "sessionId is required");
        };
        let sid = sid.to_string();
        let mut prompt = params.get("prompt").cloned().unwrap_or(json!([]));
        let Some(s) = self.sessions.get(&sid) else {
            return self
                .editor
                .respond_error(id, NOT_FOUND, &format!("no session {sid}"));
        };
        if s.pending.is_some() {
            return self.editor.respond_error(
                id,
                INVALID_PARAMS,
                "a turn is already running in this thread",
            );
        }
        // Nothing attached: maybe an agent started since.
        if s.agent.is_none() {
            let first = match self.running().await {
                Ok(a) => a
                    .first()
                    .map(|a| a.spec.name.clone())
                    .ok_or_else(empty_message),
                Err(e) => Err(e),
            };
            match first {
                Ok(name) => match self.attach(&sid, &name, false).await {
                    Ok(r) => self.after_attach(&sid, r),
                    Err(e) => return self.editor.respond_error(id, INTERNAL, &e),
                },
                Err(msg) => {
                    self.say(&sid, &msg);
                    return self.editor.respond(id, json!({"stopReason": "end_turn"}));
                }
            }
        }
        let text = text_of(&prompt);
        let command = text.trim().trim_start_matches('/');
        if text.trim().starts_with('/') && (command == TAKE_OVER || command == "takeover") {
            return self.take_over(id, &sid).await;
        }
        if text.trim().starts_with('/') && command == RELEASE {
            return self.release(id, &sid).await;
        }
        let Some(s) = self.sessions.get(&sid) else {
            return;
        };
        let (Some(agent), Some(conn)) = (s.agent.clone(), s.conn.clone()) else {
            return self
                .editor
                .respond_error(id, INTERNAL, "the daemon connection closed");
        };
        unnamespace(&s.harness, &mut prompt);
        if s.role == Role::Watcher
            && let Some(d) = &s.driver
        {
            let msg = watching(&agent, &d.client);
            return self
                .editor
                .respond_error(id, codes::NOT_DRIVER as i64, &msg);
        }
        let res = call::<methods::AgentSend>(
            &conn,
            &cortadis_daemon_protocol::attach::SendParams {
                name: agent.clone(),
                prompt: prompt.as_array().cloned().unwrap_or_default(),
            },
        )
        .await;
        match res {
            Ok(SendResult { turn, .. }) => {
                if let Some(s) = self.sessions.get_mut(&sid) {
                    s.mine.insert(turn);
                    s.pending = Some((id, turn));
                }
            }
            Err(e) => self.editor.respond_error(id, e.code, &e.message),
        }
    }

    async fn take_over(&mut self, id: Value, sid: &str) {
        let Some(agent) = self.sessions.get(sid).and_then(|s| s.agent.clone()) else {
            return self.editor.respond(id, json!({"stopReason": "end_turn"}));
        };
        let Some(conn) = self.sessions.get(sid).and_then(|s| s.conn.clone()) else {
            return self
                .editor
                .respond_error(id, INTERNAL, "the daemon connection closed");
        };
        let res = call::<methods::AgentAttach>(
            &conn,
            &AttachParams {
                name: agent.clone(),
                client: self.client.clone(),
                take_over: true,
                history: false,
            },
        )
        .await;
        match res {
            Ok(r) => {
                if let Some(s) = self.sessions.get_mut(sid) {
                    s.role = r.role;
                    s.driver = r.driver.clone();
                }
                self.say(sid, &format!("You are driving {agent} now."));
                self.after_attach_status(sid, &r);
                self.editor.respond(id, json!({"stopReason": "end_turn"}));
            }
            Err(e) => self.editor.respond_error(id, e.code, &e.message),
        }
    }

    /// `/release`: stop driving, keep watching.
    async fn release(&mut self, id: Value, sid: &str) {
        let Some(s) = self.sessions.get(sid) else {
            return;
        };
        let (Some(agent), Some(conn)) = (s.agent.clone(), s.conn.clone()) else {
            return self.editor.respond(id, json!({"stopReason": "end_turn"}));
        };
        if s.role != Role::Driver {
            self.say(
                sid,
                &format!("This thread is not driving {agent}; it is watching."),
            );
            return self.editor.respond(id, json!({"stopReason": "end_turn"}));
        }
        let res = call::<methods::AgentRelease>(
            &conn,
            &DetachParams {
                name: agent.clone(),
            },
        )
        .await;
        match res {
            Ok(()) => {
                self.say(
                    sid,
                    &format!(
                        "You stopped driving {agent}; this thread is watching. Send /{TAKE_OVER} (or, while nobody drives, any prompt) to drive again."
                    ),
                );
                self.editor.respond(id, json!({"stopReason": "end_turn"}));
            }
            Err(e) if e.code == codes::METHOD_NOT_FOUND as i64 => self.editor.respond_error(
                id,
                e.code,
                "the running daemon is too old for /release; restart it",
            ),
            Err(e) => self.editor.respond_error(id, e.code, &e.message),
        }
    }

    async fn daemon(&mut self, sid: &str, generation: u64, msg: Incoming) {
        let Incoming::Notification { method, params } = msg else {
            return;
        };
        if method != cortadis_daemon_protocol::rpc::EVENT_NOTIFICATION {
            return;
        }
        let Ok(n) = serde_json::from_value::<EventNotification>(params) else {
            return;
        };
        let Some(s) = self.sessions.get_mut(sid) else {
            return;
        };
        if s.generation != generation {
            return;
        }
        let agent = s.agent.clone().unwrap_or_default();
        match n.event {
            Event::AcpUpdate { turn, update, .. } => {
                let echo = update.get("sessionUpdate").and_then(Value::as_str)
                    == Some("user_message_chunk")
                    && turn.is_some_and(|t| s.mine.contains(&t));
                if !echo {
                    self.relay(sid, update);
                }
            }
            Event::SessionTurnEnded {
                turn: Some(t),
                stop_reason,
                ..
            } => {
                s.mine.remove(&t);
                if s.pending.as_ref().is_some_and(|(_, p)| *p == t)
                    && let Some((id, _)) = s.pending.take()
                {
                    if stop_reason == "error" {
                        self.editor.respond_error(
                            id,
                            INTERNAL,
                            &format!(
                                "the harness failed the turn; see `{} logs {agent}`",
                                FLAVOR.cli_bin
                            ),
                        );
                    } else {
                        self.editor.respond(id, json!({"stopReason": stop_reason}));
                    }
                }
            }
            Event::SessionExited { exit, .. } => {
                s.mine.clear();
                let pending = s.pending.take();
                let reason = serde_json::to_value(exit.reason)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                let msg = format!(
                    "{agent}'s session ended ({reason}). Start it again with `{} run {agent}`.",
                    FLAVOR.cli_bin
                );
                if let Some((id, _)) = pending {
                    self.editor.respond_error(id, INTERNAL, &msg);
                }
                self.say(sid, &msg);
            }
            Event::DriverChanged { driver, .. } => {
                let was = s.role;
                let me = s.attachment;
                s.driver = driver.clone();
                s.role = if driver.as_ref().is_some_and(|d| d.id == me) {
                    Role::Driver
                } else {
                    Role::Watcher
                };
                match (&driver, was, s.role) {
                    (Some(d), Role::Driver, Role::Watcher) => {
                        let offered: Vec<u64> = s.offered.drain().map(|(_, r)| r).collect();
                        for r in offered {
                            self.editor
                                .notify("$/cancel_request", &json!({"requestId": r}));
                        }
                        self.say(
                            sid,
                            &format!(
                                "{} took over {agent}. This thread is read only now; send /{TAKE_OVER} to drive again.",
                                d.client
                            ),
                        );
                    }
                    (None, Role::Driver, Role::Watcher) => {
                        // Released (`/release`): withdraw what it was asked.
                        let offered: Vec<u64> = s.offered.drain().map(|(_, r)| r).collect();
                        for r in offered {
                            self.editor
                                .notify("$/cancel_request", &json!({"requestId": r}));
                        }
                    }
                    (None, Role::Watcher, _) => self.say(
                        sid,
                        &format!("Nobody drives {agent} now; your next prompt drives it."),
                    ),
                    _ => {}
                }
            }
            Event::DecisionRequested { decision } => {
                if s.role == Role::Driver {
                    self.offer(sid, decision);
                }
            }
            Event::DecisionResolved { id, answer, .. } => {
                if let Some(r) = s.offered.remove(&id)
                    && answer.via != format!("acp:{}", self.client)
                {
                    // Decided elsewhere (CLI, a room, another client, timeout).
                    self.editor
                        .notify("$/cancel_request", &json!({"requestId": r}));
                }
            }
            Event::AgentRemoved { .. } => {
                self.say(sid, &format!("{agent} was removed."));
            }
            _ => {}
        }
    }

    fn daemon_closed(&mut self, sid: &str, generation: u64) {
        let Some(s) = self.sessions.get_mut(sid) else {
            return;
        };
        if s.generation != generation {
            return;
        }
        s.conn = None;
        s.agent = None;
        if let Some((id, _)) = s.pending.take() {
            self.editor
                .respond_error(id, INTERNAL, "the Cortadis daemon closed the connection");
        }
        self.say(sid, "The Cortadis daemon stopped; this thread is detached.");
    }

    /// Offer a decision to the editor: a form for a question or plan when
    /// the client takes forms, else `session/request_permission`.
    fn offer(&mut self, sid: &str, decision: Decision) {
        let forms = self.forms;
        let Some(s) = self.sessions.get_mut(sid) else {
            return;
        };
        if s.offered.contains_key(&decision.id) {
            return;
        }
        let form = matches!(decision.kind, DecisionKind::Question | DecisionKind::Plan) && forms;
        let (method, params) = if form {
            ("elicitation/create", form_request(sid, &decision))
        } else {
            // A plan's changes need text, which a permission cannot carry.
            let options: Vec<Value> = decision
                .options
                .iter()
                .filter(|o| !(decision.kind == DecisionKind::Plan && o.id == plan::CHANGES))
                .map(|o| {
                    json!({
                        "optionId": o.id,
                        "name": o.label,
                        "kind": option_kind(&o.id, o.description.as_deref()),
                    })
                })
                .collect();
            if options.is_empty() {
                if decision.kind == DecisionKind::Question {
                    self.say(
                        sid,
                        &format!(
                            "{} asks: {}\nThis editor cannot show a text answer. Answer with `{} decide {} --text \"...\"`.",
                            decision.agent, decision.prompt, FLAVOR.cli_bin, decision.id
                        ),
                    );
                }
                return;
            }
            let tool_call = match decision.context.extra.get("acp_tool_call") {
                Some(v) if v.get("toolCallId").is_some() => {
                    let mut v = v.clone();
                    // Codex sends the plan in rawInput only.
                    if decision.kind == DecisionKind::Plan
                        && v.get("content")
                            .and_then(Value::as_array)
                            .is_none_or(|c| c.is_empty())
                        && let Some(plan) = &decision.context.detail
                    {
                        v["content"] =
                            json!([{"type": "content", "content": {"type": "text", "text": plan}}]);
                    }
                    v
                }
                _ => json!({
                    "toolCallId": decision.id,
                    "title": decision.prompt,
                    "kind": "other",
                    "rawInput": decision.context.detail,
                }),
            };
            (
                "session/request_permission",
                json!({"sessionId": sid, "toolCall": tool_call, "options": options}),
            )
        };
        let (rid, rx) = self.editor.request_with_id(method, &params);
        s.offered.insert(decision.id.clone(), rid);
        let tx = self.tx.clone();
        let sid = sid.to_string();
        let form = form.then_some(decision.kind);
        tokio::spawn(async move {
            let reply = crate::acp::wait(rx.await);
            let _ = tx.send(Msg::Permission {
                sid,
                decision: decision.id,
                form,
                reply,
            });
        });
    }

    async fn permission_answer(
        &mut self,
        sid: &str,
        decision: &str,
        form: Option<DecisionKind>,
        reply: Reply,
    ) {
        let via = self.via();
        let Some(s) = self.sessions.get_mut(sid) else {
            return;
        };
        if s.offered.remove(decision).is_none() || s.role != Role::Driver {
            return;
        }
        let Some(conn) = s.conn.clone() else { return };
        let (option, text) = match form {
            Some(kind) => match reply.ok().and_then(|v| form_answer(kind, &v)) {
                Some(a) => a,
                // Declined or cancelled: the other paths still can answer.
                None => return,
            },
            None => {
                let option = reply.ok().and_then(|v| {
                    (v.pointer("/outcome/outcome")?.as_str()? == "selected")
                        .then(|| v.pointer("/outcome/optionId")?.as_str().map(str::to_string))
                        .flatten()
                });
                // Cancelled: `session/cancel` (or the daemon) settles it.
                let Some(option) = option else { return };
                (Some(option), None)
            }
        };
        let res = call::<methods::DecisionAnswer>(
            &conn,
            &DecisionAnswerParams {
                id: decision.to_string(),
                option,
                text,
                via,
            },
        )
        .await;
        if let Err(e) = res {
            eprintln!("decision {decision}: {}", e.message);
            if form.is_some() {
                self.say(sid, &format!("That answer was not taken: {}.", e.message));
            }
        }
    }
}

/// Decisions already waiting when this session became the driver.
async fn offer_waiting(
    conn: Arc<Peer>,
    name: String,
    sid: String,
    generation: u64,
    tx: mpsc::UnboundedSender<Msg>,
) {
    let Ok(list) =
        call::<methods::DecisionList>(&conn, &DecisionListParams { agent: Some(name) }).await
    else {
        return;
    };
    for decision in list {
        // Delivered like the event, so the main loop offers it.
        let n = EventNotification {
            subscription: 0,
            event: Event::DecisionRequested { decision },
        };
        let msg = Incoming::Notification {
            method: cortadis_daemon_protocol::rpc::EVENT_NOTIFICATION.into(),
            params: serde_json::to_value(n).unwrap_or_default(),
        };
        if tx
            .send(Msg::Daemon {
                sid: sid.clone(),
                generation,
                msg,
            })
            .is_err()
        {
            return;
        }
    }
}

/// A question or plan as a form elicitation: `answer` (the options) and,
/// when the decision takes text, `text`. A plan's message carries the plan.
fn form_request(sid: &str, d: &Decision) -> Value {
    let mut props = serde_json::Map::new();
    if !d.options.is_empty() {
        let one_of: Vec<Value> = d
            .options
            .iter()
            .map(|o| {
                let mut v = json!({"const": o.id, "title": o.label});
                if let Some(desc) = &o.description {
                    v["description"] = json!(desc);
                }
                v
            })
            .collect();
        let mut answer = json!({"type": "string", "title": "Answer", "oneOf": one_of});
        if let Some(r) = &d.recommended {
            answer["default"] = json!(r);
        }
        props.insert("answer".into(), answer);
    }
    if d.allow_text {
        let (title, desc) = if d.kind == DecisionKind::Plan {
            (
                "Changes",
                "What to change; the agent revises the plan (optional)",
            )
        } else if d.options.is_empty() {
            ("Answer", "Your answer")
        } else {
            ("Other", "Your own answer instead of an option (optional)")
        };
        props.insert(
            "text".into(),
            json!({"type": "string", "title": title, "description": desc}),
        );
    }
    let mut message = d.prompt.clone();
    if let Some(detail) = &d.context.detail {
        message.push_str("\n\n");
        message.push_str(detail);
    }
    json!({
        "mode": "form",
        "sessionId": sid,
        "message": message,
        "requestedSchema": {"type": "object", "properties": props},
    })
}

/// The option and text of a form answer; None when declined or empty.
fn form_answer(kind: DecisionKind, v: &Value) -> Option<(Option<String>, Option<String>)> {
    if v.get("action")?.as_str()? != "accept" {
        return None;
    }
    let field = |k: &str| {
        v.pointer(&format!("/content/{k}"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let (mut option, text) = (field("answer"), field("text"));
    // A plan with changes typed in is a "changes" answer, whatever was picked
    // (or not) beside them, unless it was approved.
    if kind == DecisionKind::Plan && text.is_some() && option.as_deref() != Some(plan::YES) {
        option = Some(plan::CHANGES.into());
    }
    // The form offers text instead of an option, and may come back with the
    // prefilled recommended one beside it.
    if kind == DecisionKind::Question && text.is_some() {
        option = None;
    }
    (option.is_some() || text.is_some()).then_some((option, text))
}

fn watching(agent: &str, client: &str) -> String {
    format!(
        "{agent} is driven by {client}. This thread is watching read only; send /{TAKE_OVER} to drive it."
    )
}

/// The ACP permission option kind for a decision option.
fn option_kind(id: &str, description: Option<&str>) -> &'static str {
    const KINDS: [&str; 4] = ["allow_once", "allow_always", "reject_once", "reject_always"];
    if let Some(k) = description.and_then(|d| KINDS.iter().find(|k| **k == d)) {
        return k;
    }
    let id = id.to_ascii_lowercase();
    if ["deny", "reject", "no", "cancel"]
        .iter()
        .any(|p| id.starts_with(p))
    {
        "reject_once"
    } else {
        "allow_once"
    }
}

/// Unix seconds as ISO 8601 UTC.
fn iso8601(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil from days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601(1_798_416_000), "2026-12-28T00:00:00Z");
        assert_eq!(iso8601(951_782_400 + 3661), "2000-02-29T01:01:01Z");
    }

    #[test]
    fn plan_forms() {
        let d = Decision {
            id: "dec-1".into(),
            agent: "a".into(),
            session: None,
            kind: DecisionKind::Plan,
            prompt: "Approve this plan?".into(),
            options: crate::ask::plan_options(),
            recommended: None,
            allow_text: true,
            context: cortadis_daemon_protocol::decision::DecisionContext {
                detail: Some("1. x".into()),
                ..Default::default()
            },
            asked_at: 0,
            deadline: None,
        };
        let f = form_request("s", &d);
        assert_eq!(f["message"], "Approve this plan?\n\n1. x");
        assert_eq!(
            f["requestedSchema"]["properties"]["answer"]["oneOf"][2]["const"],
            "changes"
        );
        assert_eq!(
            f["requestedSchema"]["properties"]["text"]["title"],
            "Changes"
        );
        let v = json!({"action": "accept", "content": {"answer": "no", "text": "smaller"}});
        assert_eq!(
            form_answer(DecisionKind::Plan, &v),
            Some((Some("changes".into()), Some("smaller".into())))
        );
        let v = json!({"action": "accept", "content": {"answer": "yes"}});
        assert_eq!(
            form_answer(DecisionKind::Plan, &v),
            Some((Some("yes".into()), None))
        );
        assert_eq!(
            form_answer(DecisionKind::Plan, &json!({"action": "decline"})),
            None
        );
        let v = json!({"action": "accept", "content": {"answer": "1", "text": "mine"}});
        assert_eq!(
            form_answer(DecisionKind::Question, &v),
            Some((None, Some("mine".into())))
        );
        assert_eq!(
            form_answer(
                DecisionKind::Question,
                &json!({"action": "accept", "content": {}})
            ),
            None
        );
    }

    #[test]
    fn kinds() {
        assert_eq!(option_kind("allow", Some("allow_once")), "allow_once");
        assert_eq!(option_kind("deny", None), "reject_once");
        assert_eq!(option_kind("allow", Some("Deliver")), "allow_once");
    }
}
