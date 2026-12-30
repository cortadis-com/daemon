//! A scripted ACP agent for the daemon's tests. Speaks ACP v1 over stdio
//! (one JSON-RPC message per line) and never calls a model.
//!
//! Incoming requests are parsed with the `agent-client-protocol-schema`
//! types, so a test fails if the daemon sends something off spec; replies
//! are plain JSON, which the daemon parses with the same types.
//!
//! What a prompt does depends on its first word:
//!
//! - `permission`: an execute tool call plus `session/request_permission`
//!   (allow / reject), then says which option it got. Like Claude Code, it
//!   asks only in modes `default`, `acceptEdits` and `plan`; in `auto` and
//!   `bypassPermissions` it runs without asking.
//! - `edit`: the same for an edit tool call, which `acceptEdits` also allows.
//! - `mode`: says the session's permission mode.
//! - `slow`: runs until `session/cancel`, then stops with `cancelled`.
//! - `tool`, `plan`: a tool call, or a plan.
//! - `ask`: asks one question as claude-agent-acp sends AskUserQuestion
//!   (`elicitation/create`, a `question_0` choice field and a
//!   `question_0_custom` free-text field), then says `answer: <action>
//!   <content>`. Without form elicitation from the client, says so.
//! - `ask-text`: a free-text question as codex-acp sends
//!   `request_user_input` without choices.
//! - `ask-codex`: two questions as codex-acp sends `request_user_input`: one
//!   that takes an own answer (with "None of the above" and a note field) and
//!   one that takes only its choices.
//! - `ask-withdraw`: asks, then withdraws the request (`$/cancel_request`).
//! - `propose-codex`: proposes a plan as codex-acp does (`implement_plan`,
//!   `revise_plan`; the plan in `rawInput` only).
//! - `propose`: proposes a plan as claude-agent-acp sends ExitPlanMode (a
//!   `switch_mode` tool call with `rawInput.plan`, options `exit-plan-*` and
//!   `reject`), then says `plan: <option>`; a reject stops the turn as
//!   `cancelled`, as Claude Code does. A prompt starting `Revise the plan:`
//!   says `revising: <rest>`, or proposes again when the rest is `again`.
//! - `env`: says `FOO=$FOO`.
//! - `history`: says how many earlier prompts the session has seen.
//! - `mcp <method>`: calls the session's first MCP server (HTTP or stdio)
//!   with that JSON-RPC method and says `mcp: <reply>`.
//! - `pass`: calls the Cortadis `pass` tool through the first MCP server and
//!   says `mcp: <reply>`.
//! - `connect <host:port>`: opens a TCP connection and says
//!   `connect: ok` or `connect: failed (<why>)`.
//! - `reply <words>`: says the rest of the first line, as is.
//! - `chunks <json array>`: says each string of the array (the rest of the
//!   first line) as its own message chunk, byte for byte; a `null` is a tool
//!   call in between.
//! - `crash` / `exit`: exits with 3 / 0.
//! - anything else: a thought, `echo: <text>` in two chunks, and a usage update.
//!
//! Environment: `FAKE_ACP_VERSION` (agentInfo.version, default 1.0.0),
//! `FAKE_ACP_PROTOCOL` (protocolVersion, default 1), `FAKE_ACP_NO_LOAD`
//! (no session/load), `FAKE_ACP_RESUME` (advertise session/resume),
//! `FAKE_ACP_MCP_HTTP` (advertise HTTP MCP servers),
//! `FAKE_ACP_STATE` (folder for session histories, default the temp dir),
//! `FAKE_ACP_MODES` (how modes are offered: `modes` (default, session modes
//! and `session/set_mode`), `config` (a `mode` config option and
//! `session/set_config_option`) or `none`), `FAKE_ACP_INITIAL_MODE` (default
//! `auto`, like a machine whose Claude settings pick auto mode),
//! `FAKE_ACP_REFUSE_MODE` (refuse mode changes), `FAKE_ACP_COMMANDS` (send
//! an `available_commands_update` with `compact` and `release` once a
//! session is set up).

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol_schema::v1 as acp;
use serde_json::{Value, json};

type Pending = Arc<Mutex<HashMap<u64, Sender<Value>>>>;

struct Agent {
    out: Mutex<std::io::Stdout>,
    pending: Pending,
    next_id: AtomicU64,
    cancels: Mutex<HashMap<String, Arc<AtomicBool>>>,
    modes: Mutex<HashMap<String, String>>,
    state: PathBuf,
    /// The client advertised form elicitation.
    forms: AtomicBool,
}

const MODES: &[(&str, &str)] = &[
    ("default", "Manual"),
    ("acceptEdits", "Accept edits"),
    ("plan", "Plan"),
    ("auto", "Auto"),
    ("bypassPermissions", "Bypass permissions"),
];

impl Agent {
    fn send(&self, v: Value) {
        let mut o = self.out.lock().unwrap();
        let _ = writeln!(o, "{v}");
        let _ = o.flush();
    }

    fn reply(&self, id: &Value, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn error(&self, id: &Value, code: i64, msg: &str) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}}));
    }

    /// The harness's own slash commands, with `FAKE_ACP_COMMANDS`.
    fn commands(&self, session: &str) {
        if std::env::var_os("FAKE_ACP_COMMANDS").is_none() {
            return;
        }
        self.update(
            session,
            json!({"sessionUpdate": "available_commands_update", "availableCommands": [
                {"name": "compact", "description": "Compact the context"},
                {"name": "release", "description": "The harness's own release"},
            ]}),
        );
    }

    fn update(&self, session: &str, update: Value) {
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": session, "update": update},
        }));
    }

    fn say(&self, session: &str, text: &str) {
        self.update(
            session,
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}),
        );
    }

    /// Send a request to the client and wait for its answer (or cancel).
    fn request(&self, method: &str, params: Value, cancel: &AtomicBool) -> Option<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = channel();
        self.pending.lock().unwrap().insert(id, tx);
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        // Per spec the client answers even a cancelled request (outcome
        // cancelled), so just wait for it.
        let _ = cancel;
        rx.recv().ok()
    }

    fn mode(&self, session: &str) -> String {
        self.modes
            .lock()
            .unwrap()
            .get(session)
            .cloned()
            .unwrap_or_else(|| env_or("FAKE_ACP_INITIAL_MODE", "auto"))
    }

    /// `modes` or `configOptions` for a session setup result.
    fn offer(&self, session: &str, result: &mut Value) {
        let current = self.mode(session);
        match env_or("FAKE_ACP_MODES", "modes").as_str() {
            "modes" => {
                result["modes"] = json!({
                    "currentModeId": current,
                    "availableModes": MODES.iter().map(|(id, name)| json!({"id": id, "name": name})).collect::<Vec<_>>(),
                });
            }
            "config" => result["configOptions"] = self.config_options(&current),
            _ => {}
        }
    }

    fn config_options(&self, current: &str) -> Value {
        json!([{
            "id": "mode",
            "name": "Mode",
            "category": "mode",
            "type": "select",
            "currentValue": current,
            "options": MODES.iter().map(|(id, name)| json!({"value": id, "name": name})).collect::<Vec<_>>(),
        }])
    }

    fn history_path(&self, session: &str) -> PathBuf {
        self.state.join(format!("{session}.json"))
    }

    fn history(&self, session: &str) -> Option<Vec<(String, String)>> {
        let s = std::fs::read_to_string(self.history_path(session)).ok()?;
        serde_json::from_str(&s).ok()
    }

    fn save(&self, session: &str, h: &[(String, String)]) {
        let _ = std::fs::write(
            self.history_path(session),
            serde_json::to_string(h).unwrap(),
        );
    }

    fn cancel_flag(&self, session: &str) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        self.cancels
            .lock()
            .unwrap()
            .insert(session.to_string(), flag.clone());
        flag
    }

    fn turn(&self, session: &str, text: &str, cancel: &AtomicBool) -> &'static str {
        let mut history = self.history(session).unwrap_or_default();
        let word = match text.strip_prefix("Revise the plan:") {
            Some(rest) if rest.trim() == "again" => "propose",
            _ => text.split_whitespace().next().unwrap_or(""),
        };
        let reply: String = match word {
            "crash" => {
                eprintln!("crashing");
                std::process::exit(3);
            }
            "exit" => {
                eprintln!("bye");
                std::process::exit(0);
            }
            "env" => {
                let var = text.split_whitespace().nth(1).unwrap_or("FOO");
                format!("{var}={}", std::env::var(var).unwrap_or_default())
            }
            "history" => format!("history: {} prompts", history.len()),
            "mcp" => {
                let method = text.split_whitespace().nth(1).unwrap_or("tools/list");
                format!("mcp: {}", call_mcp(method, Value::Null))
            }
            "pass" => format!(
                "mcp: {}",
                call_mcp(
                    "tools/call",
                    json!({"name": "pass", "arguments": {"room": "eng"}})
                )
            ),
            "connect" => {
                let addr = text.split_whitespace().nth(1).unwrap_or("");
                let r = std::net::ToSocketAddrs::to_socket_addrs(addr)
                    .map_err(|e| e.to_string())
                    .and_then(|mut a| a.next().ok_or_else(|| "no address".to_string()))
                    .and_then(|a| {
                        std::net::TcpStream::connect_timeout(&a, Duration::from_secs(5))
                            .map_err(|e| e.to_string())
                    });
                match r {
                    Ok(_) => "connect: ok".into(),
                    Err(e) => format!("connect: failed ({e})"),
                }
            }
            "reply" => {
                let line = text.lines().next().unwrap_or("");
                line.strip_prefix("reply").unwrap_or("").trim().to_string()
            }
            "chunks" => {
                let line = text.lines().next().unwrap_or("");
                let parts: Vec<Option<String>> =
                    serde_json::from_str(line.strip_prefix("chunks").unwrap_or("").trim())
                        .unwrap_or_default();
                for p in &parts {
                    match p {
                        Some(t) => self.say(session, t),
                        None => {
                            self.update(session, json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Read README.md", "kind": "read", "status": "in_progress"}));
                            self.update(session, json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed"}));
                        }
                    }
                }
                let said: String = parts.into_iter().flatten().collect();
                history.push((text.to_string(), said));
                self.save(session, &history);
                return "end_turn";
            }
            "slow" => {
                self.say(session, "working");
                while !cancel.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                return "cancelled";
            }
            "tool" => {
                self.update(session, json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Read README.md", "kind": "read", "status": "in_progress"}));
                self.update(session, json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed"}));
                "read it".into()
            }
            "plan" => {
                self.update(
                    session,
                    json!({"sessionUpdate": "plan", "entries": [
                        {"content": "look around", "priority": "high", "status": "completed"},
                        {"content": "fix it", "priority": "medium", "status": "pending"},
                    ]}),
                );
                "planned".into()
            }
            "mode" => format!("mode: {}", self.mode(session)),
            "ask" | "ask-text" | "ask-codex" | "ask-withdraw"
                if !self.forms.load(Ordering::Relaxed) =>
            {
                "ask: the client has no form elicitation".into()
            }
            "ask" | "ask-text" | "ask-codex" | "ask-withdraw" => {
                let req = if word == "ask-codex" {
                    json!({
                        "mode": "form",
                        "sessionId": session,
                        "toolCallId": "q3",
                        "message": "Codex needs your input to continue.",
                        "requestedSchema": {"type": "object", "properties": {
                            "env": {"type": "string", "title": "Where to deploy?", "description": "Environment",
                                "oneOf": [
                                    {"const": "Staging (Recommended)", "title": "Staging (Recommended)"},
                                    {"const": "Prod", "title": "Prod"},
                                    {"const": "None of the above", "title": "None of the above", "description": "Provide a different answer in the note field."},
                                ],
                                "_meta": {"codex": {"isOther": true, "isSecret": false}}},
                            "env_note": {"type": "string", "title": "Additional answer or note",
                                "_meta": {"codex": {"questionId": "env", "role": "user_note", "isSecret": false}}},
                            "size": {"type": "string", "title": "Which size?", "description": "Size",
                                "oneOf": [{"const": "Small", "title": "Small"}, {"const": "Large", "title": "Large"}],
                                "_meta": {"codex": {"isOther": false, "isSecret": false}}},
                        }, "required": ["env", "size"]},
                        "_meta": {"codex": {"autoResolutionMs": null}},
                    })
                } else if word != "ask-text" {
                    json!({
                        "mode": "form",
                        "sessionId": session,
                        "toolCallId": "q1",
                        "message": "Which database should we use?",
                        "requestedSchema": {"type": "object", "properties": {
                            "question_0": {"type": "string", "title": "Database", "oneOf": [
                                {"const": "Postgres (Recommended)", "title": "Postgres (Recommended)", "description": "Scales"},
                                {"const": "SQLite", "title": "SQLite", "description": "One file"},
                            ]},
                            "question_0_custom": {"type": "string", "title": "Other", "description": "Type your own answer, or add a note to the option you chose above (optional)."},
                        }},
                    })
                } else {
                    json!({
                        "mode": "form",
                        "sessionId": session,
                        "toolCallId": "q2",
                        "message": "Codex needs your input to continue.",
                        "requestedSchema": {"type": "object", "properties": {
                            "name": {"type": "string", "title": "What should the service be called?", "_meta": {"codex": {"isOther": false, "isSecret": false}}},
                        }, "required": ["name"]},
                    })
                };
                // The request must parse as an ACP elicitation.
                serde_json::from_value::<acp::CreateElicitationRequest>(req.clone())
                    .expect("an ACP elicitation request");
                let answer = if word == "ask-withdraw" {
                    let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                    let (tx, rx) = channel();
                    self.pending.lock().unwrap().insert(id, tx);
                    self.send(json!({"jsonrpc": "2.0", "id": id, "method": "elicitation/create", "params": req}));
                    std::thread::sleep(Duration::from_millis(200));
                    self.send(json!({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": id}}));
                    rx.recv().ok()
                } else {
                    self.request("elicitation/create", req, cancel)
                };
                let result = answer.and_then(|v| v.get("result").cloned());
                let parsed = result
                    .clone()
                    .and_then(|r| serde_json::from_value::<acp::CreateElicitationResponse>(r).ok());
                match (parsed, result) {
                    (Some(_), Some(r)) => {
                        if r["action"] == "cancel" && cancel.load(Ordering::Relaxed) {
                            return "cancelled";
                        }
                        let content = r.get("content").cloned().unwrap_or(Value::Null);
                        format!("answer: {} {content}", r["action"].as_str().unwrap_or("?"))
                    }
                    (_, r) => format!("answer: not an elicitation response: {r:?}"),
                }
            }
            "propose" | "propose-codex" => {
                let plan = "1. Add a cache\n2. Test it";
                self.update(session, json!({"sessionUpdate": "tool_call", "toolCallId": "p1", "title": "Approve Plan", "kind": "switch_mode", "status": "pending", "rawInput": {"plan": plan}}));
                let codex = json!({
                    "sessionId": session,
                    "toolCall": {"toolCallId": "plan-review:1", "title": "Implement this plan?", "kind": "switch_mode", "status": "pending", "rawInput": {"plan": plan}},
                    "options": [
                        {"optionId": "implement_plan", "name": "Yes, implement this plan", "kind": "allow_once"},
                        {"optionId": "revise_plan", "name": "No, and tell Codex what to do differently", "kind": "reject_once"},
                    ],
                });
                let claude = json!({
                        "sessionId": session,
                        "toolCall": {"toolCallId": "p1", "title": "Ready to code?", "kind": "switch_mode", "rawInput": {"plan": plan},
                            "content": [{"type": "content", "content": {"type": "text", "text": plan}}]},
                        "options": [
                            {"optionId": "exit-plan-auto", "name": "Yes, and use auto mode", "kind": "allow_always"},
                            {"optionId": "exit-plan-bypass", "name": "Yes, and bypass permissions", "kind": "allow_always"},
                            {"optionId": "exit-plan-default", "name": "Yes, manually approve edits", "kind": "allow_once"},
                            {"optionId": "reject", "name": "No, keep planning", "kind": "reject_once"},
                        ],
                });
                let req = if word == "propose" { claude } else { codex };
                let answer = self.request("session/request_permission", req, cancel);
                let parsed = answer.as_ref().and_then(|v| v.get("result")).and_then(|r| {
                    serde_json::from_value::<acp::RequestPermissionResponse>(r.clone()).ok()
                });
                match parsed.map(|p| p.outcome) {
                    Some(acp::RequestPermissionOutcome::Selected(s)) => {
                        let id = s.option_id.0.to_string();
                        self.say(session, &format!("plan: {id}"));
                        if id == "revise_plan" {
                            history.push((text.to_string(), format!("plan: {id}")));
                            self.save(session, &history);
                            return "end_turn";
                        }
                        if id == "reject" {
                            history.push((text.to_string(), format!("plan: {id}")));
                            self.save(session, &history);
                            return "cancelled";
                        }
                        format!("building with {id}")
                    }
                    _ => return "cancelled",
                }
            }
            "Revise" => format!(
                "revising: {}",
                text.strip_prefix("Revise the plan:").unwrap_or(text).trim()
            ),
            "permission" | "edit" => {
                let (title, kind, input) = if word == "edit" {
                    (
                        "Write notes.txt",
                        "edit",
                        json!({"file_path": "notes.txt", "content": "hi"}),
                    )
                } else {
                    (
                        "rm -rf build",
                        "execute",
                        json!({"command": "rm -rf build"}),
                    )
                };
                self.update(session, json!({"sessionUpdate": "tool_call", "toolCallId": "t2", "title": title, "kind": kind, "status": "pending", "rawInput": input}));
                let mode = self.mode(session);
                let asks = match mode.as_str() {
                    "default" | "plan" => true,
                    "acceptEdits" => kind != "edit",
                    _ => false,
                };
                if !asks {
                    self.update(session, json!({"sessionUpdate": "tool_call_update", "toolCallId": "t2", "status": "completed"}));
                    let reply = format!("permission: not asked in {mode}");
                    self.say(session, &reply);
                    history.push((text.to_string(), reply));
                    self.save(session, &history);
                    return "end_turn";
                }
                let answer = self.request(
                    "session/request_permission",
                    json!({
                        "sessionId": session,
                        "toolCall": {"toolCallId": "t2", "title": title, "kind": kind, "rawInput": input},
                        "options": [
                            {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                            {"optionId": "allow-always", "name": "Always allow", "kind": "allow_always"},
                            {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
                        ],
                    }),
                    cancel,
                );
                let parsed = answer.as_ref().and_then(|v| v.get("result")).and_then(|r| {
                    serde_json::from_value::<acp::RequestPermissionResponse>(r.clone()).ok()
                });
                match parsed.map(|p| p.outcome) {
                    Some(acp::RequestPermissionOutcome::Selected(s)) => {
                        let id = s.option_id.0.to_string();
                        let status = if id.starts_with("allow") {
                            "completed"
                        } else {
                            "failed"
                        };
                        self.update(session, json!({"sessionUpdate": "tool_call_update", "toolCallId": "t2", "status": status}));
                        format!("permission: {id}")
                    }
                    Some(acp::RequestPermissionOutcome::Cancelled) | None
                        if cancel.load(Ordering::Relaxed) =>
                    {
                        return "cancelled";
                    }
                    other => format!("permission: {other:?}"),
                }
            }
            _ => {
                self.update(session, json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": format!("thinking about {text}")}}));
                self.say(session, "ec");
                self.say(session, &format!("ho: {text}"));
                let n = history.len() as u64 + 1;
                self.update(session, json!({"sessionUpdate": "usage_update", "used": 1000 * n, "size": 200000, "cost": {"amount": 0.01 * n as f64, "currency": "USD"}}));
                history.push((text.to_string(), format!("echo: {text}")));
                self.save(session, &history);
                return "end_turn";
            }
        };
        self.say(session, &reply);
        history.push((text.to_string(), reply));
        self.save(session, &history);
        "end_turn"
    }
}

fn main() {
    let state = std::env::var_os("FAKE_ACP_STATE")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("fake-acp-agent"));
    let _ = std::fs::create_dir_all(&state);
    let agent = Arc::new(Agent {
        out: Mutex::new(std::io::stdout()),
        pending: Arc::new(Mutex::new(HashMap::new())),
        next_id: AtomicU64::new(1000),
        cancels: Mutex::new(HashMap::new()),
        modes: Mutex::new(HashMap::new()),
        state,
        forms: AtomicBool::new(false),
    });
    eprintln!(
        "fake agent ready in {} agent={} session={}",
        std::env::current_dir().unwrap().display(),
        std::env::var("CORTADIS_AGENT").unwrap_or_default(),
        std::env::var("CORTADIS_SESSION").unwrap_or_default(),
    );
    let sessions = AtomicU64::new(1);

    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            eprintln!("bad line: {line}");
            continue;
        };
        let id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            // A response to one of our requests.
            if let Some(n) = id.as_ref().and_then(Value::as_u64)
                && let Some(tx) = agent.pending.lock().unwrap().remove(&n)
            {
                let _ = tx.send(msg);
            }
            continue;
        };
        let id = id.unwrap_or(Value::Null);
        if let Some(servers) = params.get("mcpServers").and_then(Value::as_array) {
            *MCP.lock().unwrap() = servers.clone();
        }
        match method {
            "initialize" => {
                let req: acp::InitializeRequest =
                    serde_json::from_value(params).expect("initialize params");
                eprintln!("client {:?}", req.client_info.map(|i| i.name));
                let forms = req
                    .client_capabilities
                    .elicitation
                    .as_ref()
                    .is_some_and(|e| e.supports_form());
                agent.forms.store(forms, Ordering::Relaxed);
                let protocol: u64 = env_or("FAKE_ACP_PROTOCOL", "1").parse().unwrap_or(1);
                let mut caps = json!({
                    "loadSession": std::env::var_os("FAKE_ACP_NO_LOAD").is_none(),
                    "promptCapabilities": {"image": false},
                    "auth": {"status": {}},
                });
                if std::env::var_os("FAKE_ACP_RESUME").is_some() {
                    caps["sessionCapabilities"] = json!({"resume": {}});
                }
                if std::env::var_os("FAKE_ACP_MCP_HTTP").is_some() {
                    caps["mcpCapabilities"] = json!({"http": true});
                }
                agent.reply(&id, json!({
                    "protocolVersion": protocol,
                    "agentCapabilities": caps,
                    "authMethods": [],
                    "agentInfo": {"name": "cortadis-fake-agent", "version": env_or("FAKE_ACP_VERSION", "1.0.0")},
                }));
            }
            "auth/status" => agent.reply(&id, json!({"state": "authenticated"})),
            "session/new" => {
                let req: acp::NewSessionRequest =
                    serde_json::from_value(params).expect("session/new params");
                assert!(req.cwd.is_absolute(), "cwd must be absolute");
                let sid = format!(
                    "fake-{}-{}",
                    std::process::id(),
                    sessions.fetch_add(1, Ordering::Relaxed)
                );
                agent.save(&sid, &[]);
                eprintln!("new session {sid} in {}", req.cwd.display());
                let mut result = json!({"sessionId": sid});
                agent.offer(&sid, &mut result);
                agent.reply(&id, result);
                agent.commands(&sid);
            }
            "session/load" | "session/resume" => {
                let sid = if method == "session/load" {
                    let req: acp::LoadSessionRequest =
                        serde_json::from_value(params).expect("session/load params");
                    req.session_id.0.to_string()
                } else {
                    let req: acp::ResumeSessionRequest =
                        serde_json::from_value(params).expect("session/resume params");
                    req.session_id.0.to_string()
                };
                match agent.history(&sid) {
                    Some(h) => {
                        if method == "session/load" {
                            for (p, r) in &h {
                                agent.update(&sid, json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": p}}));
                                agent.say(&sid, r);
                            }
                        }
                        eprintln!("{method} {sid}");
                        let mut result = json!({});
                        agent.offer(&sid, &mut result);
                        agent.reply(&id, result);
                        agent.commands(&sid);
                    }
                    None => agent.error(&id, -32002, "session not found"),
                }
            }
            "session/prompt" => {
                let req: acp::PromptRequest =
                    serde_json::from_value(params).expect("session/prompt params");
                let sid = req.session_id.0.to_string();
                let text: String = req
                    .prompt
                    .iter()
                    .filter_map(|b| match b {
                        acp::ContentBlock::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect();
                let cancel = agent.cancel_flag(&sid);
                let agent = agent.clone();
                std::thread::spawn(move || {
                    let stop = agent.turn(&sid, &text, &cancel);
                    agent.reply(&id, json!({"stopReason": stop}));
                });
            }
            "session/set_mode" | "session/set_config_option" => {
                let (sid, mode) = if method == "session/set_mode" {
                    let req: acp::SetSessionModeRequest =
                        serde_json::from_value(params).expect("session/set_mode params");
                    (req.session_id.0.to_string(), req.mode_id.0.to_string())
                } else {
                    let req: acp::SetSessionConfigOptionRequest =
                        serde_json::from_value(params).expect("session/set_config_option params");
                    assert_eq!(req.config_id.0.as_ref(), "mode");
                    let v = req
                        .value
                        .as_value_id()
                        .expect("a select value")
                        .0
                        .to_string();
                    (req.session_id.0.to_string(), v)
                };
                if std::env::var_os("FAKE_ACP_REFUSE_MODE").is_some() {
                    agent.error(&id, -32603, "mode changes are refused");
                } else if !MODES.iter().any(|(m, _)| *m == mode) {
                    agent.error(&id, -32602, &format!("Invalid Mode: {mode}"));
                } else {
                    eprintln!("{method} {sid} {mode}");
                    agent.modes.lock().unwrap().insert(sid, mode.clone());
                    if method == "session/set_mode" {
                        agent.reply(&id, json!({}));
                    } else {
                        agent.reply(&id, json!({"configOptions": agent.config_options(&mode)}));
                    }
                }
            }
            "session/cancel" => {
                let req: acp::CancelNotification =
                    serde_json::from_value(params).expect("session/cancel params");
                if let Some(f) = agent.cancels.lock().unwrap().get(req.session_id.0.as_ref()) {
                    f.store(true, Ordering::Relaxed);
                }
            }
            _ if id.is_null() => {}
            other => agent.error(&id, -32601, &format!("method not found: {other}")),
        }
    }
}

fn env_or(k: &str, d: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| d.to_string())
}

/// The session's MCP servers, from the last session/new, load or resume.
static MCP: Mutex<Vec<Value>> = Mutex::new(Vec::new());

/// Call the first MCP server with `method` (and `params` unless null); the
/// reply body, or why not.
fn call_mcp(method: &str, params: Value) -> String {
    let Some(server) = MCP.lock().unwrap().first().cloned() else {
        return "no server".into();
    };
    let mut body = json!({"jsonrpc": "2.0", "id": 1, "method": method});
    if !params.is_null() {
        body["params"] = params;
    }
    let body = body.to_string();
    if let Some(url) = server.get("url").and_then(Value::as_str) {
        let Some(addr) = url
            .strip_prefix("http://")
            .and_then(|r| r.split('/').next())
        else {
            return format!("bad url {url}");
        };
        let path = url.splitn(4, '/').nth(3).unwrap_or("");
        let Ok(mut sock) = std::net::TcpStream::connect(addr) else {
            return format!("cannot connect to {addr}");
        };
        let mut req = format!(
            "POST /{path} HTTP/1.1\r\nhost: {addr}\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n",
            body.len()
        );
        for h in server["headers"].as_array().into_iter().flatten() {
            req.push_str(&format!(
                "{}: {}\r\n",
                h["name"].as_str().unwrap_or(""),
                h["value"].as_str().unwrap_or("")
            ));
        }
        req.push_str("\r\n");
        req.push_str(&body);
        let _ = sock.write_all(req.as_bytes());
        let mut out = String::new();
        let _ = std::io::Read::read_to_string(&mut sock, &mut out);
        let status = out.split(' ').nth(1).unwrap_or("?").to_string();
        let body = out.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
        format!("http {status} {body}")
    } else {
        let mut cmd = std::process::Command::new(server["command"].as_str().unwrap_or(""));
        for a in server["args"].as_array().into_iter().flatten() {
            cmd.arg(a.as_str().unwrap_or(""));
        }
        for e in server["env"].as_array().into_iter().flatten() {
            cmd.env(
                e["name"].as_str().unwrap_or(""),
                e["value"].as_str().unwrap_or(""),
            );
        }
        let child = cmd
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn();
        let Ok(mut child) = child else {
            return "cannot start the stdio server".into();
        };
        let mut stdin = child.stdin.take().unwrap();
        let _ = writeln!(stdin, "{body}");
        drop(stdin);
        let out = child.wait_with_output().map(|o| (o.stdout, o.stderr));
        match out {
            Ok((o, e)) => format!(
                "stdio {}{}",
                String::from_utf8_lossy(&o).trim(),
                String::from_utf8_lossy(&e).trim()
            ),
            Err(e) => format!("stdio failed: {e}"),
        }
    }
}
