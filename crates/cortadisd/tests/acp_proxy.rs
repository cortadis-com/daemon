#![cfg(unix)]
//! `cortadisd acp` driven as an ACP client would drive it (Zed, T3 Code),
//! with the fake ACP agent as the harness behind a running agent: list,
//! attach with replay, prompt and stream, a permission routed to the
//! driving client, room prompts queued behind the driver, cancel, take-over,
//! a read-only watcher refused, a permission decided elsewhere, detach
//! leaving the agent running, questions and plans as forms (or permission
//! requests without forms), and the empty state. No model calls.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use agent_client_protocol_schema::v1 as acp;
use common::*;
use cortadis_daemon_protocol::FLAVOR;
use cortadis_daemon_protocol::agent::*;
use cortadis_daemon_protocol::client::Client;
use cortadis_daemon_protocol::decision::DecisionAnswerParams;
use cortadis_daemon_protocol::events::{Event, EventNotification, SubscribeParams, Topic};
use cortadis_daemon_protocol::methods::*;
use cortadis_daemon_protocol::rpc::codes;
use serde_json::{Value, json};

/// An editor: `cortadisd acp` on pipes.
struct Editor {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    next: u64,
}

impl Editor {
    fn start(d: &TestDaemon, client: &str) -> Self {
        Self::start_with(d, client, json!({}))
    }

    fn start_with(d: &TestDaemon, client: &str, caps: Value) -> Self {
        let mut cmd = command(&d.home.0);
        cmd.arg("acp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take();
        let out = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                if std::env::var_os("ACP_TEST_TRACE").is_some() {
                    eprintln!("<- {line}");
                }
                let v: Value = serde_json::from_str(&line).expect("the proxy prints only JSON-RPC");
                assert_eq!(v["jsonrpc"], "2.0");
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        let mut e = Editor {
            child,
            stdin,
            rx,
            next: 1,
        };
        let init = e
            .call(
                "initialize",
                json!({"protocolVersion": 1, "clientCapabilities": caps, "clientInfo": {"name": client.to_lowercase(), "title": client, "version": "1.0"}}),
            )
            .unwrap();
        let init: acp::InitializeResponse = serde_json::from_value(init).unwrap();
        assert!(init.agent_capabilities.load_session);
        assert!(init.agent_capabilities.session_capabilities.list.is_some());
        assert_eq!(init.agent_info.unwrap().name, "cortadis");
        e
    }

    fn send(&mut self, v: Value) {
        let s = self.stdin.as_mut().unwrap();
        writeln!(s, "{v}").unwrap();
        s.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next;
        self.next += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn respond(&mut self, id: &Value, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn next_msg(&mut self) -> Value {
        self.rx
            .recv_timeout(Duration::from_secs(20))
            .expect("a message from the proxy")
    }

    /// Messages until `f` matches; the others are dropped.
    fn wait<T>(&mut self, mut f: impl FnMut(&Value) -> Option<T>) -> T {
        loop {
            let m = self.next_msg();
            if let Some(v) = f(&m) {
                return v;
            }
        }
    }

    fn response(&mut self, id: u64) -> Result<Value, Value> {
        self.wait(|m| {
            (m.get("method").is_none() && m["id"] == id).then(|| match m.get("error") {
                Some(e) => Err(e.clone()),
                None => Ok(m["result"].clone()),
            })
        })
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let id = self.request(method, params);
        self.response(id)
    }

    /// Agent text streamed on `sid` until it contains `needle`.
    fn agent_text(&mut self, sid: &str, needle: &str) -> String {
        let mut text = String::new();
        self.wait(|m| {
            if let Some(t) = chunk(m, sid, "agent_message_chunk") {
                text.push_str(&t);
            }
            text.contains(needle).then_some(())
        });
        text
    }

    fn prompt(&mut self, sid: &str, text: &str) -> u64 {
        self.request(
            "session/prompt",
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]}),
        )
    }

    fn load(&mut self, sid: &str) -> u64 {
        self.request(
            "session/load",
            json!({"sessionId": sid, "cwd": "/", "mcpServers": []}),
        )
    }

    /// The next `session/request_permission`: (request id, params).
    fn permission_request(&mut self) -> (Value, Value) {
        self.wait(|m| {
            (m["method"] == "session/request_permission")
                .then(|| (m["id"].clone(), m["params"].clone()))
        })
    }

    /// The next `elicitation/create`: (request id, params).
    fn elicitation(&mut self) -> (Value, Value) {
        self.wait(|m| {
            (m["method"] == "elicitation/create").then(|| (m["id"].clone(), m["params"].clone()))
        })
    }

    /// Close stdin (the editor closed the thread) and wait for exit.
    fn close(mut self) {
        drop(self.stdin.take());
        let st = self.child.wait().unwrap();
        assert!(st.success(), "cortadisd acp exited with {st}");
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Text of a `session/update` chunk of `kind` on session `sid`.
fn chunk(m: &Value, sid: &str, kind: &str) -> Option<String> {
    if m["method"] != "session/update" || m["params"]["sessionId"] != sid {
        return None;
    }
    let u = &m["params"]["update"];
    (u["sessionUpdate"] == kind)
        .then(|| u["content"]["text"].as_str().map(str::to_string))
        .flatten()
}

fn spec(d: &TestDaemon, name: &str) -> AgentSpec {
    let mut s = AgentSpec::new(name, "fake", d.project(name));
    s.env
        .insert("FAKE_ACP_STATE".into(), d.project("fake-state"));
    s.mounts.push(Mount {
        path: d.project("fake-state"),
        read_only: false,
    });
    s
}

fn events(d: &TestDaemon, agent: &str) -> Client {
    let mut ev = d.client();
    ev.call::<Subscribe>(&SubscribeParams {
        topics: vec![Topic::Session, Topic::Decision, Topic::Attach],
        agent: Some(agent.into()),
    })
    .unwrap();
    ev
}

fn wait_event<T>(ev: &mut Client, mut f: impl FnMut(&Event) -> Option<T>) -> T {
    loop {
        let n = ev.next_notification().expect("event");
        let e: EventNotification = serde_json::from_value(n.params).unwrap();
        if let Some(v) = f(&e.event) {
            return v;
        }
    }
}

fn turn_ended(ev: &mut Client) -> String {
    wait_event(ev, |e| match e {
        Event::SessionTurnEnded { stop_reason, .. } => Some(stop_reason.clone()),
        _ => None,
    })
}

fn state(c: &mut Client, name: &str) -> AgentState {
    c.call::<AgentGet>(&NameParams { name: name.into() })
        .unwrap()
        .state
}

fn stop_reason(r: Result<Value, Value>) -> String {
    r.expect("prompt answered")["stopReason"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn attach_drive_take_over_and_detach() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = events(&d, "rev");
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "rev"),
        move_here: false,
    })
    .unwrap();
    c.call::<AgentRun>(&RunParams {
        name: "rev".into(),
        prompt: Some("hello".into()),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(turn_ended(&mut ev), "end_turn");

    // Zed lists the running agent and attaches: recent output replays first.
    let mut zed = Editor::start(&d, "Zed");
    let list: acp::ListSessionsResponse =
        serde_json::from_value(zed.call("session/list", json!({})).unwrap()).unwrap();
    assert_eq!(list.sessions.len(), 1);
    assert_eq!(list.sessions[0].session_id.0.as_ref(), "rev");
    assert_eq!(
        list.sessions[0].title.as_deref(),
        Some("rev (fake)"),
        "agent (harness)"
    );
    let id = zed.load("rev");
    let user = zed.wait(|m| chunk(m, "rev", "user_message_chunk"));
    assert_eq!(user, "hello");
    let reply = zed.wait(|m| chunk(m, "rev", "agent_message_chunk"));
    assert_eq!(reply, "echo: hello", "replayed chunks are joined");
    let loaded = zed.response(id).unwrap();
    let opt = &loaded["configOptions"][0];
    assert_eq!(opt["id"], "agent");
    assert_eq!(opt["currentValue"], "rev");
    assert_eq!(opt["category"], "model");

    // Prompt and stream. The prompt itself is not echoed back to its sender.
    let id = zed.prompt("rev", "world");
    let mut echoed = false;
    let mut text = String::new();
    let stop = zed.wait(|m| {
        echoed |= chunk(m, "rev", "user_message_chunk").is_some();
        if let Some(t) = chunk(m, "rev", "agent_message_chunk") {
            text.push_str(&t);
        }
        (m["id"] == id && m.get("method").is_none()).then(|| m["result"]["stopReason"].clone())
    });
    assert_eq!(stop, "end_turn");
    assert_eq!(text, "echo: world");
    assert!(!echoed);

    // A permission goes to the driving client; its answer settles the decision.
    let id = zed.prompt("rev", "permission");
    let (rid, params) = zed.permission_request();
    let req: acp::RequestPermissionRequest = serde_json::from_value(params).unwrap();
    assert_eq!(req.session_id.0.as_ref(), "rev");
    assert_eq!(req.tool_call.fields.title.as_deref(), Some("rm -rf build"));
    assert_eq!(req.options.len(), 3);
    zed.respond(
        &rid,
        json!({"outcome": {"outcome": "selected", "optionId": "allow"}}),
    );
    let answer = wait_event(&mut ev, |e| match e {
        Event::DecisionResolved { answer, .. } => Some(answer.clone()),
        _ => None,
    });
    assert_eq!(answer.via, "acp:Zed");
    assert_eq!(answer.option.as_deref(), Some("allow"));
    zed.agent_text("rev", "permission: allow");
    assert_eq!(stop_reason(zed.response(id)), "end_turn");

    // A room request (any prompt from outside) queues behind the driver's
    // turn and streams to the client; cancel ends the driver's turn.
    let id = zed.prompt("rev", "slow");
    zed.agent_text("rev", "working");
    c.call::<AgentPrompt>(&PromptParams {
        name: "rev".into(),
        text: "from the room".into(),
        ..Default::default()
    })
    .unwrap();
    zed.notify("session/cancel", json!({"sessionId": "rev"}));
    assert_eq!(stop_reason(zed.response(id)), "cancelled");
    let user = zed.wait(|m| chunk(m, "rev", "user_message_chunk"));
    assert_eq!(user, "from the room");
    zed.agent_text("rev", "echo: from the room");

    // T3 Code attaches second: it watches, and its prompts are refused.
    let mut t3 = Editor::start(&d, "T3 Code");
    let id = t3.load("rev");
    t3.response(id).unwrap();
    t3.agent_text("rev", "rev is driven by Zed");
    let err = t3.call(
        "session/prompt",
        json!({"sessionId": "rev", "prompt": [{"type": "text", "text": "hi"}]}),
    );
    let err = err.unwrap_err();
    assert_eq!(err["code"], codes::NOT_DRIVER);
    assert!(
        err["message"].as_str().unwrap().contains("driven by Zed"),
        "{err}"
    );

    // T3 Code takes over; Zed is told and becomes read only.
    let id = t3.prompt("rev", "/take-over");
    t3.agent_text("rev", "You are driving rev now.");
    assert_eq!(stop_reason(t3.response(id)), "end_turn");
    zed.agent_text("rev", "T3 Code took over rev");
    let err = zed
        .call(
            "session/prompt",
            json!({"sessionId": "rev", "prompt": [{"type": "text", "text": "mine"}]}),
        )
        .unwrap_err();
    assert_eq!(err["code"], codes::NOT_DRIVER);

    // Zed watches T3 Code's turn, prompt included.
    let id = t3.prompt("rev", "again");
    assert_eq!(stop_reason(t3.response(id)), "end_turn");
    let user = zed.wait(|m| chunk(m, "rev", "user_message_chunk"));
    assert_eq!(user, "again");
    zed.agent_text("rev", "echo: again");

    // A permission decided elsewhere (the CLI): the client's request is
    // withdrawn and its late answer changes nothing.
    let id = t3.prompt("rev", "permission");
    let (rid, _) = t3.permission_request();
    let dec = wait_event(&mut ev, |e| match e {
        Event::DecisionRequested { decision } => Some(decision.id.clone()),
        _ => None,
    });
    c.call::<DecisionAnswer>(&DecisionAnswerParams {
        id: dec,
        option: Some("reject".into()),
        text: None,
        via: "cli".into(),
    })
    .unwrap();
    t3.wait(|m| {
        (m["method"] == "$/cancel_request" && m["params"]["requestId"] == rid).then_some(())
    });
    t3.respond(
        &rid,
        json!({"outcome": {"outcome": "selected", "optionId": "allow"}}),
    );
    t3.agent_text("rev", "permission: reject");
    assert_eq!(stop_reason(t3.response(id)), "end_turn");

    // T3 Code closes: the agent keeps running and the lock is free.
    t3.close();
    zed.agent_text("rev", "Nobody drives rev now");
    assert_eq!(state(&mut c, "rev"), AgentState::Running);
    let id = zed.prompt("rev", "back");
    zed.agent_text("rev", "echo: back");
    assert_eq!(stop_reason(zed.response(id)), "end_turn");

    // Clients never start agents: once it is stopped, prompts are refused.
    c.call::<AgentStop>(&NameParams { name: "rev".into() })
        .unwrap();
    zed.agent_text("rev", "rev's session ended");
    let err = zed
        .call(
            "session/prompt",
            json!({"sessionId": "rev", "prompt": [{"type": "text", "text": "wake up"}]}),
        )
        .unwrap_err();
    assert_eq!(err["code"], codes::NOT_RUNNING);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains(&format!("Start it with `{} run rev`", FLAVOR.cli_bin)),
        "{err}"
    );
    assert_eq!(state(&mut c, "rev"), AgentState::Stopped);
    zed.close();
    assert_eq!(state(&mut c, "rev"), AgentState::Stopped);
}

#[test]
fn questions_and_plans_reach_the_driving_client() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = events(&d, "rev");
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "rev"),
        move_here: false,
    })
    .unwrap();
    c.call::<AgentRun>(&RunParams {
        name: "rev".into(),
        ..Default::default()
    })
    .unwrap();

    // Zed takes forms: a plan comes as one, and changes typed there reject
    // it and become the next prompt.
    let mut zed = Editor::start_with(&d, "Zed", json!({"elicitation": {"form": {}}}));
    let id = zed.load("rev");
    zed.response(id).unwrap();
    let id = zed.prompt("rev", "propose");
    let (rid, params) = zed.elicitation();
    let req: acp::CreateElicitationRequest = serde_json::from_value(params.clone()).unwrap();
    assert!(req.message.contains("1. Add a cache"), "{}", req.message);
    let props = &params["requestedSchema"]["properties"];
    let options: Vec<&str> = props["answer"]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["const"].as_str().unwrap())
        .collect();
    assert_eq!(options, ["yes", "no", "changes"]);
    assert_eq!(props["text"]["title"], "Changes");
    zed.respond(
        &rid,
        json!({"action": "accept", "content": {"answer": "no", "text": "cache in Redis"}}),
    );
    let answer = wait_event(&mut ev, |e| match e {
        Event::DecisionResolved { answer, .. } => Some(answer.clone()),
        _ => None,
    });
    assert_eq!(answer.via, "acp:Zed");
    assert_eq!(answer.option.as_deref(), Some("changes"));
    assert_eq!(answer.text.as_deref(), Some("cache in Redis"));
    zed.agent_text("rev", "plan: reject");
    // The revision runs inside the editor's prompt.
    let user = zed.wait(|m| {
        assert!(m.get("method").is_some(), "ended before the revision: {m}");
        chunk(m, "rev", "user_message_chunk")
    });
    assert_eq!(user, "Revise the plan: cache in Redis");
    zed.agent_text("rev", "revising: cache in Redis");
    assert_eq!(stop_reason(zed.response(id)), "end_turn");

    // A question as a form, answered with an option.
    let id = zed.prompt("rev", "ask");
    let (rid, params) = zed.elicitation();
    assert_eq!(params["message"], "Which database should we use?");
    assert_eq!(
        params["requestedSchema"]["properties"]["answer"]["default"],
        "1"
    );
    zed.respond(
        &rid,
        json!({"action": "accept", "content": {"answer": "2"}}),
    );
    zed.agent_text("rev", r#"answer: accept {"question_0":"SQLite"}"#);
    assert_eq!(stop_reason(zed.response(id)), "end_turn");
    zed.close();

    // T3 Code takes no forms: the question comes as a permission request
    // with its options.
    let mut t3 = Editor::start(&d, "T3 Code");
    let id = t3.load("rev");
    t3.response(id).unwrap();
    let id = t3.prompt("rev", "ask");
    let (rid, params) = t3.permission_request();
    let req: acp::RequestPermissionRequest = serde_json::from_value(params).unwrap();
    let names: Vec<&str> = req.options.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(names, ["Postgres (Recommended)", "SQLite"]);
    t3.respond(
        &rid,
        json!({"outcome": {"outcome": "selected", "optionId": "1"}}),
    );
    t3.agent_text(
        "rev",
        r#"answer: accept {"question_0":"Postgres (Recommended)"}"#,
    );
    assert_eq!(stop_reason(t3.response(id)), "end_turn");

    // A plan there shows its text and offers yes and no.
    let id = t3.prompt("rev", "propose-codex");
    let (rid, params) = t3.permission_request();
    assert_eq!(
        params["toolCall"]["content"][0]["content"]["text"],
        "1. Add a cache\n2. Test it"
    );
    assert_eq!(params["options"].as_array().unwrap().len(), 2);
    t3.respond(
        &rid,
        json!({"outcome": {"outcome": "selected", "optionId": "yes"}}),
    );
    t3.agent_text("rev", "plan: implement_plan");
    assert_eq!(stop_reason(t3.response(id)), "end_turn");

    // A free-text question: the thread says where to answer it.
    let id = t3.prompt("rev", "ask-text");
    t3.agent_text("rev", "What should the service be called?");
    t3.notify("session/cancel", json!({"sessionId": "rev"}));
    assert_eq!(stop_reason(t3.response(id)), "cancelled");
    t3.close();
}

#[test]
fn new_session_picks_an_agent_and_switches() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    for name in ["alpha", "beta"] {
        c.call::<AgentCreate>(&CreateParams {
            spec: spec(&d, name),
            move_here: false,
        })
        .unwrap();
        c.call::<AgentRun>(&RunParams {
            name: name.into(),
            ..Default::default()
        })
        .unwrap();
    }
    let beta_dir = d.project("beta");
    let mut zed = Editor::start(&d, "Zed");
    // The agent whose folder is the client's cwd.
    let r = zed
        .call("session/new", json!({"cwd": beta_dir, "mcpServers": []}))
        .unwrap();
    let sid = r["sessionId"].as_str().unwrap().to_string();
    assert!(sid.starts_with("beta~"), "{sid}");
    let opt = &r["configOptions"][0];
    assert_eq!(opt["currentValue"], "beta");
    let values: Vec<&str> = opt["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["value"].as_str().unwrap())
        .collect();
    assert_eq!(values, ["alpha", "beta"]);
    zed.wait(|m| {
        (m["params"]["update"]["sessionUpdate"] == "available_commands_update").then_some(())
    });
    let id = zed.prompt(&sid, "one");
    zed.agent_text(&sid, "echo: one");
    assert_eq!(stop_reason(zed.response(id)), "end_turn");

    // Switch the thread to alpha with the agent picker.
    let r = zed
        .call(
            "session/set_config_option",
            json!({"sessionId": sid, "configId": "agent", "value": "alpha"}),
        )
        .unwrap();
    assert_eq!(r["configOptions"][0]["currentValue"], "alpha");
    let mut ev = events(&d, "alpha");
    let id = zed.prompt(&sid, "two");
    zed.agent_text(&sid, "echo: two");
    assert_eq!(stop_reason(zed.response(id)), "end_turn");
    assert_eq!(turn_ended(&mut ev), "end_turn");
    zed.close();
    assert_eq!(state(&mut c, "alpha"), AgentState::Running);
    assert_eq!(state(&mut c, "beta"), AgentState::Running);
}

#[test]
fn empty_state() {
    let d = TestDaemon::with_fake("");
    let mut zed = Editor::start(&d, "Zed");
    let list = zed.call("session/list", json!({})).unwrap();
    assert_eq!(list["sessions"], json!([]));
    let r = zed
        .call("session/new", json!({"cwd": "/", "mcpServers": []}))
        .unwrap();
    let sid = r["sessionId"].as_str().unwrap().to_string();
    let msg = format!(
        "No agents running. Start one with `{} run <name>`.",
        FLAVOR.cli_bin
    );
    zed.agent_text(&sid, &msg);
    let id = zed.prompt(&sid, "anyone there?");
    zed.agent_text(&sid, &msg);
    assert_eq!(stop_reason(zed.response(id)), "end_turn");
    // Loading an unknown agent is an error, and nothing was created.
    let id = zed.load("ghost");
    assert!(zed.response(id).is_err());
    let mut c = d.client();
    assert!(
        c.call::<AgentList>(&ListParams { all: true })
            .unwrap()
            .is_empty()
    );
    zed.close();
}

#[test]
fn old_subscriptions_do_not_get_attach_events() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    // Every topic, the way a protocol 4 client subscribes.
    let mut all = d.client();
    all.call::<Subscribe>(&SubscribeParams::default()).unwrap();
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "a"),
        move_here: false,
    })
    .unwrap();
    c.call::<AgentRun>(&RunParams {
        name: "a".into(),
        prompt: Some("hi".into()),
        ..Default::default()
    })
    .unwrap();
    let mut saw_attach = false;
    wait_event(&mut all, |e| {
        saw_attach |= matches!(e, Event::AcpUpdate { .. } | Event::DriverChanged { .. });
        matches!(e, Event::SessionTurnEnded { .. }).then_some(())
    });
    assert!(!saw_attach);
}

/// A new attach after the first client disconnects still replays the last
/// transcript entries (joined chunks).
#[test]
fn attach_replay_after_reconnect() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = events(&d, "rev");
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "rev"),
        move_here: false,
    })
    .unwrap();
    c.call::<AgentRun>(&RunParams {
        name: "rev".into(),
        prompt: Some("hello".into()),
        ..Default::default()
    })
    .unwrap();
    wait_event(&mut ev, |e| {
        matches!(e, Event::SessionTurnEnded { .. }).then_some(())
    });

    let mut first = d.client();
    let a = first
        .call::<AgentAttach>(&cortadis_daemon_protocol::attach::AttachParams {
            name: "rev".into(),
            client: "one".into(),
            take_over: false,
            history: true,
        })
        .unwrap();
    let joined = a
        .history
        .iter()
        .find(|u| u["sessionUpdate"] == "agent_message_chunk")
        .and_then(|u| u["content"]["text"].as_str())
        .unwrap_or("");
    assert_eq!(joined, "echo: hello", "{:?}", a.history);
    drop(first);

    let mut second = d.client();
    let b = second
        .call::<AgentAttach>(&cortadis_daemon_protocol::attach::AttachParams {
            name: "rev".into(),
            client: "two".into(),
            take_over: true,
            history: true,
        })
        .unwrap();
    let joined = b
        .history
        .iter()
        .find(|u| u["sessionUpdate"] == "agent_message_chunk")
        .and_then(|u| u["content"]["text"].as_str())
        .unwrap_or("");
    assert_eq!(joined, "echo: hello", "{:?}", b.history);
    assert!(!d.home.0.join("transcripts/rev/session.log").exists());
}

/// The names in the thread's latest `available_commands_update`.
fn command_names(m: &Value, sid: &str) -> Option<Vec<String>> {
    if m["method"] != "session/update" || m["params"]["sessionId"] != sid {
        return None;
    }
    let u = &m["params"]["update"];
    (u["sessionUpdate"] == "available_commands_update").then(|| {
        u["availableCommands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect()
    })
}

#[test]
fn harness_commands_pass_through_and_release() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = events(&d, "rev");
    let mut s = spec(&d, "rev");
    s.env.insert("FAKE_ACP_COMMANDS".into(), "1".into());
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap();
    c.call::<AgentRun>(&RunParams {
        name: "rev".into(),
        prompt: Some("hello".into()),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(turn_ended(&mut ev), "end_turn");

    // The harness's commands are offered next to ours; its `release`
    // collides with ours and is namespaced.
    let mut zed = Editor::start(&d, "Zed");
    let id = zed.load("rev");
    let names = zed.wait(|m| command_names(m, "rev").filter(|n| n.iter().any(|n| n == "compact")));
    assert_eq!(names, ["take-over", "release", "compact", "fake:release"]);
    zed.response(id).unwrap();

    // Both reach the harness as its own slash commands.
    let id = zed.prompt("rev", "/compact");
    zed.agent_text("rev", "echo: /compact");
    assert_eq!(stop_reason(zed.response(id)), "end_turn");
    let id = zed.prompt("rev", "/fake:release now");
    zed.agent_text("rev", "echo: /release now");
    assert_eq!(stop_reason(zed.response(id)), "end_turn");

    // `/release`: Zed stops driving and keeps watching.
    let mut t3 = Editor::start(&d, "T3 Code");
    let id = t3.load("rev");
    t3.response(id).unwrap();
    t3.agent_text("rev", "rev is driven by Zed");
    let id = zed.prompt("rev", "/release");
    zed.agent_text("rev", "You stopped driving rev");
    assert_eq!(stop_reason(zed.response(id)), "end_turn");
    // The lock is free (earlier events show Zed taking it).
    wait_event(&mut ev, |e| match e {
        Event::DriverChanged { driver: None, .. } => Some(()),
        _ => None,
    });
    t3.agent_text("rev", "Nobody drives rev now");

    // T3 Code's next prompt drives; Zed still watches the turn.
    let id = t3.prompt("rev", "mine");
    t3.agent_text("rev", "echo: mine");
    assert_eq!(stop_reason(t3.response(id)), "end_turn");
    zed.agent_text("rev", "echo: mine");
    let err = zed
        .call(
            "session/prompt",
            json!({"sessionId": "rev", "prompt": [{"type": "text", "text": "me"}]}),
        )
        .unwrap_err();
    assert_eq!(err["code"], codes::NOT_DRIVER);
    let id = zed.prompt("rev", "/release");
    zed.agent_text("rev", "not driving rev");
    assert_eq!(stop_reason(zed.response(id)), "end_turn");
    assert_eq!(state(&mut c, "rev"), AgentState::Running);
    t3.close();
    zed.close();
}
