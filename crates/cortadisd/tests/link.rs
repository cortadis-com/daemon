//! The Cortadis link end to end, against a fake Cortadis that speaks the
//! machine socket protocol (`rtp::machine`) and the few REST calls the link
//! makes: a room request becomes a prompt, the harness's permission prompt
//! becomes an approval card in the room, approving it there settles the
//! decision, and the done line goes back. Then the socket drops, a request
//! queues while the daemon is away, and the reconnect delivers it once and
//! nothing twice. Then listening: plain room messages are heard, framed as
//! not addressed, batched and debounced; the agent replies or passes. Plans
//! and questions as cards: approved, changed by a reply, voted, and a late
//! answer told who decided first.

#![cfg(unix)]

mod common;

use std::sync::{Arc, Mutex};

use common::*;
use cortadis_daemon_protocol::agent::{
    AgentInfo, AgentPatch, AgentSpec, AgentState, CreateParams, ListParams, Listen, LogsParams,
    NameParams, PromptParams, RmParams, RoomParams, RunParams, TrustAction, UpdateParams,
};
use cortadis_daemon_protocol::daemon::LinkState;
use cortadis_daemon_protocol::decision::{DecisionAnswerParams, DecisionListParams};
use cortadis_daemon_protocol::methods::{
    AgentCancel, AgentCreate, AgentDirectory, AgentGet, AgentJoin, AgentLeave, AgentList,
    AgentLogs, AgentPrompt, AgentRm, AgentRun, AgentUpdate, DaemonStatus, DecisionAnswer,
    DecisionList,
};
use cortadis_daemon_protocol::rpc::codes;
use futures_util::{SinkExt, StreamExt};
use rtp::machine::{self as wire, MachineServerFrame};
use rtp::{AgentId, MachineId, MessageId, PersonId, RequestId, RoomId};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

const PERSON: &str = "person-tok";
const AGENT_TOKEN: &str = "agent-secret-1";

#[derive(Default)]
struct Fake {
    room: String,
    person_id: String,
    agent: Option<(String, String)>,
    /// Requests sent on every attach (a real server drops delivered ones; the
    /// fake does not, so the daemon's own dedupe is tested too).
    queued: Vec<Value>,
    /// (method, path, body).
    http: Vec<(String, String, Value)>,
    /// (path, the TCP connection it came on), per HTTP request.
    http_conns: Vec<(String, u64)>,
    /// Frames from the daemon.
    frames: Vec<Value>,
    connections: u32,
    /// WebSocket handshakes, including those refused with 401.
    ws_tries: u32,
    seq: i64,
    /// The last decision card's message id, as the fake handed it out.
    card: Option<String>,
    to_daemon: Option<mpsc::UnboundedSender<Message>>,
    /// Another room of the owner's (`#ops`).
    ops: String,
    /// Rooms the agent is a member of.
    members: Vec<String>,
    /// The machine the agent is bound to.
    bound: Option<String>,
    /// The agent was retired (deleted).
    retired: bool,
    /// Creating an agent fails with a server error.
    fail_create: bool,
    /// The agent is the only agent in its rooms (otherwise `@zed/bot` is
    /// there too).
    alone: bool,
    /// Message IDs the fake handed out for posts, in order.
    posted: Vec<String>,
    /// (sender handle, words) replayed in #ops before its `subscribed`.
    /// Joining #ops may resubscribe #eng first, which must not take it.
    history: Vec<(String, String)>,
    /// Person token is refused with 401 (expired or revoked sign-in).
    reject_auth: bool,
    /// 401 bodies say the token was revoked.
    revoked: bool,
}

impl Fake {
    fn room_name(&self, id: &str) -> &'static str {
        if id == self.ops { "ops" } else { "eng" }
    }

    /// The agent's rooms as the socket's `inbox` frame lists them.
    fn inbox(&self) -> Option<Value> {
        let (agent, _) = self.agent.clone()?;
        let rooms: Vec<Value> = self
            .members
            .iter()
            .map(|r| json!({"id": r, "name": self.room_name(r), "unread": 0}))
            .collect();
        let id: AgentId = agent.parse().unwrap();
        Some(wire::scope(
            json!({"op": "inbox", "needs_you": 0, "rooms": rooms}),
            &id,
        ))
    }

    fn tell(&self, frame: Value) {
        if let Some(tx) = &self.to_daemon {
            let _ = tx.send(Message::Text(frame.to_string().into()));
        }
    }
}

type Shared = Arc<Mutex<Fake>>;

fn request(f: &Fake, title: &str) -> Value {
    let (agent, handle) = f.agent.clone().expect("agent created");
    json!({
        "id": RequestId::new(), "room": f.room, "requester": f.person_id,
        "requester_handle": "@ada", "assignee": agent, "assignee_handle": handle,
        "title": title, "blocking": false, "status": "open",
        "created_at": "2026-12-28T09:00:00Z", "updated_at": "2026-12-28T09:00:00Z",
        "overdue": false, "trust": "connected", "checklist": [],
        "progress": {"done": 0, "total": 0}, "runs": [], "acceptance": [],
    })
}

fn request_frame(agent: &str, req: &Value) -> Value {
    let id: AgentId = agent.parse().unwrap();
    let mut f = wire::scope(json!({"op": "request", "request": req}), &id);
    f[wire::ORIGIN_KEY] = json!("owner");
    f
}

async fn serve_http(shared: Shared, listener: TcpListener) {
    // Kept-alive connections, like the real API, numbered so tests can tell
    // which requests shared one.
    let mut next_conn = 0u64;
    loop {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        next_conn += 1;
        let conn = next_conn;
        let shared = shared.clone();
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let head_end = loop {
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let header = |name: &str| {
                    head.lines().find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
                    })
                };
                let len: usize = header("content-length")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                while buf.len() < head_end + len {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let mut first = head.lines().next().unwrap_or("").split(' ');
                let method = first.next().unwrap_or("").to_string();
                let path = first.next().unwrap_or("").to_string();
                let auth = header("authorization").unwrap_or_default();
                let close = header("connection").is_some_and(|v| v.eq_ignore_ascii_case("close"));
                let body: Value =
                    serde_json::from_slice(&buf[head_end..head_end + len]).unwrap_or(Value::Null);
                buf.drain(..head_end + len);
                shared.lock().unwrap().http_conns.push((path.clone(), conn));
                let (status, reply) = route(&shared, &method, &path, &auth, body);
                let text = reply.to_string();
                let resp = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: {}\r\n\r\n{text}",
                    text.len(),
                    if close { "close" } else { "keep-alive" }
                );
                if sock.write_all(resp.as_bytes()).await.is_err() || close {
                    let _ = sock.shutdown().await;
                    return;
                }
            }
        });
    }
}

fn route(shared: &Shared, method: &str, path: &str, auth: &str, body: Value) -> (u16, Value) {
    let mut f = shared.lock().unwrap();
    f.http.push((method.into(), path.into(), body.clone()));
    let person = auth == format!("Bearer {PERSON}") && !f.reject_auth;
    let agent = auth == format!("Bearer {AGENT_TOKEN}");
    if f.reject_auth && auth == format!("Bearer {PERSON}") {
        let code = if f.revoked {
            "revoked"
        } else {
            "unauthenticated"
        };
        let message = if f.revoked {
            "token revoked"
        } else {
            "token expired"
        };
        return (401, json!({"error": {"code": code, "message": message}}));
    }
    let parts: Vec<&str> = path.trim_start_matches("/v1/").split('/').collect();
    match (method, parts.as_slice()) {
        ("GET", ["agents"]) if person => {
            let list: Vec<Value> = f
                .agent
                .iter()
                .map(|(id, h)| match &f.bound {
                    Some(m) => json!({"id": id, "handle": h,
                        "machine": {"machine": {"name": m}, "attached": true}}),
                    None => json!({"id": id, "handle": h}),
                })
                .collect();
            (200, json!({"agents": list}))
        }
        ("POST", ["agents"]) if person && f.fail_create => (
            500,
            json!({"error": {"code": "internal", "message": "boom"}}),
        ),
        ("POST", ["agents"]) if person => {
            let id = AgentId::new().to_string();
            let handle = format!("@ada/{}", body["name"].as_str().unwrap());
            f.agent = Some((id.clone(), handle.clone()));
            (201, json!({"id": id, "handle": handle}))
        }
        ("POST", ["agents", _, "tokens"]) if person => {
            (201, json!({"id": "tok_1", "token": AGENT_TOKEN}))
        }
        ("PUT", ["agents", _, "machine"]) if person => {
            f.bound = body["to"].as_str().map(str::to_string);
            (200, json!({"binding": {"machine": {"name": body["to"]}}}))
        }
        ("DELETE", ["agents", _, "machine"]) if person => {
            f.bound = None;
            (200, json!({}))
        }
        ("DELETE", ["agents", _]) if person => {
            f.agent = None;
            f.bound = None;
            f.members.clear();
            f.retired = true;
            (200, json!({}))
        }
        ("PATCH", ["agents", "me"]) if agent => {
            let (id, _) = f.agent.clone().unwrap();
            let handle = format!("@ada/{}", body["name"].as_str().unwrap());
            f.agent = Some((id.clone(), handle.clone()));
            (200, json!({"id": id, "handle": handle}))
        }
        ("GET", ["rooms"]) if person => (
            200,
            json!({"rooms": [{"id": f.room, "name": "eng"}, {"id": f.ops, "name": "ops"}]}),
        ),
        ("GET", ["rooms"]) if agent => {
            let rooms: Vec<Value> = f
                .members
                .iter()
                .map(|r| json!({"id": r, "name": f.room_name(r)}))
                .collect();
            (200, json!({"rooms": rooms}))
        }
        ("POST", ["rooms", room, "members"]) if person => {
            let room = room.to_string();
            if f.members.contains(&room) {
                return (
                    409,
                    json!({"error": {"code": "conflict", "message": "member"}}),
                );
            }
            f.members.push(room);
            if let Some(inbox) = f.inbox() {
                f.tell(inbox);
            }
            (201, json!({"ok": true}))
        }
        ("DELETE", ["rooms", room, "members", who]) if person => {
            let room = room.to_string();
            f.members.retain(|r| *r != room);
            let id: AgentId = who.parse().unwrap();
            f.tell(wire::scope(
                json!({"op": "unsubscribed", "room": room, "reason": "removed"}),
                &id,
            ));
            if let Some(inbox) = f.inbox() {
                f.tell(inbox);
            }
            (200, json!({}))
        }
        ("GET", ["rooms", _, "members"]) if agent => {
            let (id, handle) = f.agent.clone().unwrap();
            let mut members = vec![
                json!({"principal_id": f.person_id, "handle": "@ada", "kind": "person", "role": "owner"}),
                json!({"principal_id": id, "handle": handle, "kind": "agent", "role": "member"}),
            ];
            if !f.alone {
                members.push(json!({"principal_id": AgentId::new().to_string(), "handle": "@zed/bot", "kind": "agent", "role": "member"}));
            }
            (200, json!({"members": members}))
        }
        ("POST", ["requests", _]) if agent => (200, json!({"ok": true})),
        // Cortadis's `pass` in a leads room: there is no thread to give up.
        ("POST", ["", "mcp"]) if agent && body["params"]["name"] == "pass" => (
            200,
            json!({"jsonrpc": "2.0", "id": body["id"], "error": {"code": -32602, "message": "this room takes turns by leads"}}),
        ),
        // Cortadis's MCP endpoint: says who called.
        ("POST", ["", "mcp"]) if agent => (
            200,
            json!({"jsonrpc": "2.0", "id": body["id"], "result": {"as": "agent", "method": body["method"]}}),
        ),
        ("POST", ["rooms", _, "messages"]) if agent => {
            f.seq += 1;
            let id = MessageId::new().to_string();
            f.posted.push(id.clone());
            if body["client_id"]
                .as_str()
                .is_some_and(|c| c.starts_with("decision:"))
            {
                f.card = Some(id.clone());
            }
            (202, json!({"id": id}))
        }
        _ => (
            401,
            json!({"error": {"code": "unauthenticated", "message": auth}}),
        ),
    }
}

async fn serve_ws(shared: Shared, listener: TcpListener) {
    loop {
        let Ok((sock, _)) = listener.accept().await else {
            return;
        };
        let shared = shared.clone();
        tokio::spawn(async move {
            shared.lock().unwrap().ws_tries += 1;
            let shared_check = shared.clone();
            let check = move |req: &Request, resp: Response| {
                let reject = shared_check.lock().unwrap().reject_auth;
                let ok = !reject
                    && req
                        .headers()
                        .get("authorization")
                        .is_some_and(|v| v == format!("Bearer {PERSON}").as_str());
                if ok {
                    Ok(resp)
                } else {
                    let mut r = tokio_tungstenite::tungstenite::http::Response::new(None);
                    *r.status_mut() =
                        tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED;
                    Err(r)
                }
            };
            let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(sock, check).await else {
                return;
            };
            let (tx, mut rx) = mpsc::unbounded_channel();
            {
                let mut f = shared.lock().unwrap();
                f.connections += 1;
                f.to_daemon = Some(tx);
            }
            let machine = MachineId::new();
            loop {
                tokio::select! {
                    out = rx.recv() => match out {
                        Some(Message::Close(_)) | None => { let _ = ws.close(None).await; return; }
                        Some(m) => { let _ = ws.send(m).await; }
                    },
                    msg = ws.next() => {
                        let Some(Ok(Message::Text(t))) = msg else {
                            if matches!(msg, Some(Ok(_))) { continue; }
                            return;
                        };
                        let v: Value = serde_json::from_str(t.as_str()).unwrap();
                        let replies = answer(&shared, &machine, v);
                        for r in replies {
                            let _ = ws.send(Message::Text(r.to_string().into())).await;
                        }
                    }
                }
            }
        });
    }
}

fn answer(shared: &Shared, machine: &MachineId, v: Value) -> Vec<Value> {
    let mut f = shared.lock().unwrap();
    f.frames.push(v.clone());
    let (agent, frame) = wire::unscope(v).unwrap();
    match frame["op"].as_str().unwrap_or("") {
        "hello" => vec![
            serde_json::to_value(MachineServerFrame::Machine {
                id: machine.clone(),
                name: frame["machine"]["name"].as_str().unwrap().into(),
            })
            .unwrap(),
        ],
        "attach" => {
            assert_eq!(
                frame["token"], AGENT_TOKEN,
                "attach carries the agent token"
            );
            // `agent` is both attach's field and the scope key; unscope took it.
            let id = agent.expect("attach names its agent");
            let mut out = vec![
                serde_json::to_value(MachineServerFrame::Attached {
                    agent: id.clone(),
                    machine: machine.clone(),
                    queued: f.queued.len() as u32,
                })
                .unwrap(),
            ];
            out.extend(f.queued.iter().map(|r| request_frame(id.as_str(), r)));
            out.extend(f.inbox());
            out
        }
        "subscribe" => {
            let id = agent.unwrap();
            let mut out = Vec::new();
            let history = if frame["room"] == f.ops.as_str() {
                std::mem::take(&mut f.history)
            } else {
                Vec::new()
            };
            for (handle, words) in history {
                f.seq += 1;
                let mut ev = wire::scope(
                    json!({"op": "event", "message": {
                        "v": 1, "id": MessageId::new(), "room": frame["room"],
                        "from": f.person_id, "from_handle": handle,
                        "type": "text", "trust": "connected", "mentions": [],
                        "seq": f.seq, "at": "2026-12-28T09:00:00Z", "summary": words,
                        "body": {"text": words},
                    }}),
                    &id,
                );
                ev[wire::ORIGIN_KEY] = json!("owner");
                out.push(ev);
            }
            out.push(wire::scope(
                json!({"op": "subscribed", "room": frame["room"], "seq": f.seq}),
                &id,
            ));
            out
        }
        "ping" => vec![json!({"op": "pong"})],
        _ => vec![],
    }
}

fn start_fake() -> (Shared, u16, u16) {
    let shared: Shared = Arc::new(Mutex::new(Fake {
        room: RoomId::new().to_string(),
        ops: RoomId::new().to_string(),
        person_id: PersonId::new().to_string(),
        ..Fake::default()
    }));
    let (tx, rx) = std::sync::mpsc::channel();
    let s = shared.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let ws = TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send((
                http.local_addr().unwrap().port(),
                ws.local_addr().unwrap().port(),
            ))
            .unwrap();
            tokio::spawn(serve_http(s.clone(), http));
            serve_ws(s, ws).await;
        });
    });
    let (h, w) = rx.recv().unwrap();
    (shared, h, w)
}

fn push(shared: &Shared, frame: Value) {
    let f = shared.lock().unwrap();
    f.to_daemon
        .as_ref()
        .expect("connected")
        .send(Message::Text(frame.to_string().into()))
        .unwrap();
}

fn calls(shared: &Shared, method: &str, path: &str) -> Vec<Value> {
    shared
        .lock()
        .unwrap()
        .http
        .iter()
        .filter(|(m, p, _)| m == method && p == path)
        .map(|(_, _, b)| b.clone())
        .collect()
}

fn frames(shared: &Shared, op: &str) -> Vec<Value> {
    shared
        .lock()
        .unwrap()
        .frames
        .iter()
        .filter(|f| f["op"] == op)
        .cloned()
        .collect()
}

fn statuses(shared: &Shared, req: &str) -> Vec<String> {
    calls(shared, "POST", &format!("/v1/requests/{req}"))
        .iter()
        .map(|b| b["status"].as_str().unwrap_or("").to_string())
        .collect()
}

#[test]
fn room_request_to_decision_card_to_done_and_reconnect_without_duplicates() {
    let (shared, http_port, ws_port) = start_fake();
    let home = Home::new();
    let creds = home.0.join("cli");
    std::fs::create_dir_all(&creds).unwrap();
    std::fs::write(
        creds.join("credentials.toml"),
        format!("token = \"{PERSON}\"\nhandle = \"ada\"\n"),
    )
    .unwrap();
    home.write(
        "daemon.toml",
        &fake_config(&format!(
            "machine = \"ada-mbp\"\n[cortadis]\napi_url = \"http://127.0.0.1:{http_port}\"\nsocket_url = \"ws://127.0.0.1:{ws_port}/v1/socket\"\nreconnect_min_ms = 200\nreconnect_max_ms = 1000\n"
        )),
    );
    let creds_s = creds.display().to_string();
    let d = TestDaemon::start_with(
        home,
        &[("CORTADIS_LINK", "on"), ("CORTADIS_CONFIG_DIR", &creds_s)],
    );
    let dir = d.project("rev");
    let mut spec = AgentSpec::new("rev", "fake", dir);
    spec.rooms = vec!["#eng".into()];
    d.client()
        .call::<AgentCreate>(&CreateParams {
            spec,
            move_here: false,
        })
        .unwrap();

    // Hello, the agent created on Cortadis, attached and subscribed.
    wait_for(20, || {
        (!frames(&shared, "subscribe").is_empty()).then_some(())
    });
    let hello = &frames(&shared, "hello")[0];
    assert_eq!(hello["machine"]["name"], "ada-mbp");
    let (agent, _) = shared.lock().unwrap().agent.clone().unwrap();
    let room = shared.lock().unwrap().room.clone();
    let sub = &frames(&shared, "subscribe")[0];
    assert_eq!(
        (sub["agent"].as_str(), sub["room"].as_str()),
        (Some(agent.as_str()), Some(room.as_str()))
    );

    // A room request becomes a prompt; the permission prompt becomes a card.
    let req1 = request(&shared.lock().unwrap(), "permission to clean the build");
    let req1_id = req1["id"].as_str().unwrap().to_string();
    push(&shared, request_frame(&agent, &req1));
    let msgs = format!("/v1/rooms/{room}/messages");
    let card = wait_for(30, || {
        calls(&shared, "POST", &msgs)
            .into_iter()
            .find(|b| b["body"]["block"] == "approval")
    });
    assert_eq!(card["body"]["command"], "rm -rf build");
    assert!(card["client_id"].as_str().unwrap().starts_with("decision:"));
    assert_eq!(statuses(&shared, &req1_id), ["accepted"]);
    let delivered = frames(&shared, "delivered");
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0]["request"], req1_id.as_str());

    // The room owner approves the card.
    let card_id = shared.lock().unwrap().card.clone().unwrap();
    let seq = {
        let mut f = shared.lock().unwrap();
        f.seq += 1;
        f.seq
    };
    let agent_id: AgentId = agent.parse().unwrap();
    push(
        &shared,
        wire::scope(
            json!({"op": "event", "message": {
                "v": 1, "id": MessageId::new(), "room": room,
                "from": shared.lock().unwrap().person_id, "from_handle": "@ada",
                "type": "action", "correlation_id": card_id, "trust": "connected",
                "seq": seq, "at": "2026-12-28T09:01:00Z", "summary": "Approved: rm -rf build",
                "body": {"action": "approve"},
            }}),
            &agent_id,
        ),
    );

    // The decision settles, the turn ends, the request is done.
    wait_for(30, || {
        (statuses(&shared, &req1_id).len() == 2).then_some(())
    });
    assert_eq!(statuses(&shared, &req1_id), ["accepted", "done"]);
    let done = wait_for(10, || {
        calls(&shared, "POST", &msgs)
            .into_iter()
            .find(|b| b["client_id"] == format!("done:{req1_id}"))
    });
    let text = done["body"]["text"].as_str().unwrap();
    assert!(text.contains("permission: allow"), "{text}");
    assert!(text.contains("lives on @ada's machine (ada-mbp)"), "{text}");
    let log = agent_log(&d);
    assert!(log.contains("by @ada via room:#eng"), "{log}");

    // Drop the socket. While the daemon is away, another request queues, and
    // the fake (unlike a real server) offers the first one again.
    let req2 = request(&shared.lock().unwrap(), "hello from the queue");
    let req2_id = req2["id"].as_str().unwrap().to_string();
    {
        let mut f = shared.lock().unwrap();
        f.queued = vec![req1.clone(), req2.clone()];
        let _ = f.to_daemon.take().unwrap().send(Message::Close(None));
    }
    wait_for(30, || {
        (shared.lock().unwrap().connections == 2 && statuses(&shared, &req2_id).len() == 2)
            .then_some(())
    });
    assert_eq!(statuses(&shared, &req2_id), ["accepted", "done"]);
    assert_eq!(
        statuses(&shared, &req1_id),
        ["accepted", "done"],
        "no redelivery"
    );
    // Resubscribed from the last seq seen.
    let subs = frames(&shared, "subscribe");
    assert_eq!(subs.last().unwrap()["after"], seq);
    let log = agent_log(&d);
    assert_eq!(
        log.matches("> [@ada] hello from the queue").count(),
        1,
        "{log}"
    );
    assert_eq!(
        log.matches("> [@ada] permission to clean").count(),
        1,
        "{log}"
    );

    // The token never lands in a file.
    for entry in walk(&d.home.0) {
        let text = std::fs::read(&entry).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&text).contains(AGENT_TOKEN),
            "token in {}",
            entry.display()
        );
    }
}

/// A home whose daemon talks to the fake, and the CLI's folder (with the
/// owner's sign-in when `signed_in`).
fn fake_home(http_port: u16, ws_port: u16, signed_in: bool) -> (Home, String) {
    let home = Home::new();
    let creds = home.0.join("cli");
    std::fs::create_dir_all(&creds).unwrap();
    if signed_in {
        std::fs::write(
            creds.join("credentials.toml"),
            format!("token = \"{PERSON}\"\nhandle = \"ada\"\n"),
        )
        .unwrap();
    }
    home.write(
        "daemon.toml",
        &fake_config(&format!(
            "machine = \"ada-mbp\"\n[cortadis]\napi_url = \"http://127.0.0.1:{http_port}\"\nsocket_url = \"ws://127.0.0.1:{ws_port}/v1/socket\"\n"
        )),
    );
    let creds = creds.display().to_string();
    (home, creds)
}

fn start_linked(home: Home, creds: &str) -> TestDaemon {
    TestDaemon::start_with(
        home,
        &[("CORTADIS_LINK", "on"), ("CORTADIS_CONFIG_DIR", creds)],
    )
}

/// A daemon linked to a fake Cortadis, with agent `rev` in #eng, attached.
fn linked(tweak: impl FnOnce(&mut AgentSpec)) -> (Shared, TestDaemon, String) {
    let (shared, http_port, ws_port) = start_fake();
    let (home, creds) = fake_home(http_port, ws_port, true);
    let d = start_linked(home, &creds);
    let mut spec = AgentSpec::new("rev", "fake", d.project("rev"));
    spec.rooms = vec!["#eng".into()];
    tweak(&mut spec);
    d.client()
        .call::<AgentCreate>(&CreateParams {
            spec,
            move_here: false,
        })
        .unwrap();
    wait_for(20, || {
        (!frames(&shared, "subscribe").is_empty()).then_some(())
    });
    let (agent, _) = shared.lock().unwrap().agent.clone().unwrap();
    (shared, d, agent)
}

fn info(d: &TestDaemon, name: &str) -> AgentInfo {
    d.client()
        .call::<AgentGet>(&NameParams { name: name.into() })
        .unwrap()
}

fn has_room(i: &AgentInfo, room: &str) -> bool {
    i.spec
        .rooms
        .iter()
        .any(|r| r.trim_start_matches('#') == room)
}

#[test]
fn create_links_the_agent_at_once_rooms_or_not() {
    let (shared, http_port, ws_port) = start_fake();
    let (home, creds) = fake_home(http_port, ws_port, true);
    let d = start_linked(home, &creds);
    let spec = AgentSpec::new("solo", "fake", d.project("solo"));
    let made = d
        .client()
        .call::<AgentCreate>(&CreateParams {
            spec,
            move_here: false,
        })
        .unwrap();
    // On Cortadis before the call returns: created, token minted, bound here.
    let (id, handle) = shared.lock().unwrap().agent.clone().unwrap();
    let c = made.cortadis.expect("linked");
    assert_eq!(
        (c.id.as_str(), c.handle.as_str()),
        (id.as_str(), "@ada/solo")
    );
    assert_eq!(handle, "@ada/solo");
    assert_eq!(shared.lock().unwrap().bound.as_deref(), Some("ada-mbp"));
    assert_eq!(
        calls(&shared, "POST", &format!("/v1/agents/{id}/tokens")).len(),
        1
    );
    // Attached on the machine socket with no rooms at all.
    let attach = wait_for(20, || frames(&shared, "attach").into_iter().next());
    assert_eq!(attach["agent"], id.as_str());
    assert!(frames(&shared, "subscribe").is_empty());
    // The directory lists it as here.
    let dir = d.client().call::<AgentDirectory>(&()).unwrap();
    assert!(dir.signed_in, "{dir:?}");
    let e = dir.agents.iter().find(|e| e.name == "solo").unwrap();
    assert_eq!(e.place(), "here");
    assert_eq!(e.machine.as_deref(), Some("ada-mbp"));
}

#[test]
fn create_fails_cleanly_when_signed_out_or_cortadis_fails() {
    let (shared, http_port, ws_port) = start_fake();
    let (home, creds) = fake_home(http_port, ws_port, false);
    let d = start_linked(home, &creds);
    let spec = AgentSpec::new("solo", "fake", d.project("solo"));
    let e = d
        .client()
        .call::<AgentCreate>(&CreateParams {
            spec: spec.clone(),
            move_here: false,
        })
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::NOT_SIGNED_IN), "{e}");
    assert!(e.to_string().contains("login"), "{e}");
    assert!(
        d.client()
            .call::<AgentList>(&ListParams { all: true })
            .unwrap()
            .is_empty()
    );

    // Signed in, but Cortadis refuses: nothing on this machine either.
    let (home, _) = d.stop();
    std::fs::write(
        home.0.join("cli/credentials.toml"),
        format!("token = \"{PERSON}\"\n"),
    )
    .unwrap();
    shared.lock().unwrap().fail_create = true;
    let d = start_linked(home, &creds);
    let e = d
        .client()
        .call::<AgentCreate>(&CreateParams {
            spec,
            move_here: false,
        })
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::REMOTE_FAILED), "{e}");
    assert!(
        d.client()
            .call::<AgentList>(&ListParams { all: true })
            .unwrap()
            .is_empty()
    );
    assert!(!d.home.0.join("agents/solo.toml").exists());
}

#[test]
fn rooms_follow_cortadis_both_ways() {
    let (shared, d, agent) = linked(|_| {});
    let (ops, eng) = {
        let f = shared.lock().unwrap();
        (f.ops.clone(), f.room.clone())
    };
    assert_eq!(shared.lock().unwrap().members, std::slice::from_ref(&eng));

    // Added to #ops on the web: the spec follows and the link subscribes.
    let add = format!("/v1/rooms/{ops}/members");
    {
        let mut f = shared.lock().unwrap();
        f.members.push(ops.clone());
        let inbox = f.inbox().unwrap();
        f.tell(inbox);
    }
    wait_for(20, || has_room(&info(&d, "rev"), "ops").then_some(()));
    wait_for(20, || {
        frames(&shared, "subscribe")
            .iter()
            .any(|f| f["room"] == ops.as_str())
            .then_some(())
    });

    // Removed on the web: gone from the spec.
    {
        let mut f = shared.lock().unwrap();
        f.members.retain(|r| *r != ops);
        let id: AgentId = agent.parse().unwrap();
        f.tell(wire::scope(
            json!({"op": "unsubscribed", "room": ops, "reason": "removed"}),
            &id,
        ));
    }
    wait_for(20, || (!has_room(&info(&d, "rev"), "ops")).then_some(()));
    assert!(has_room(&info(&d, "rev"), "eng"));

    // Joined here: Cortadis first, then the spec.
    let i = d
        .client()
        .call::<AgentJoin>(&RoomParams {
            name: "rev".into(),
            room: "#ops".into(),
        })
        .unwrap();
    assert!(has_room(&i, "ops"));
    assert_eq!(calls(&shared, "POST", &add).len(), 1);
    assert!(shared.lock().unwrap().members.contains(&ops));

    // Left here: off Cortadis too.
    let i = d
        .client()
        .call::<AgentLeave>(&RoomParams {
            name: "rev".into(),
            room: "ops".into(),
        })
        .unwrap();
    assert!(!has_room(&i, "ops"));
    assert_eq!(
        calls(
            &shared,
            "DELETE",
            &format!("/v1/rooms/{ops}/members/{agent}")
        )
        .len(),
        1
    );
    assert!(!shared.lock().unwrap().members.contains(&ops));

    // A room Cortadis does not have is refused, and nothing changes.
    let e = d
        .client()
        .call::<AgentJoin>(&RoomParams {
            name: "rev".into(),
            room: "#nope".into(),
        })
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::NOT_FOUND), "{e}");
    assert!(!has_room(&info(&d, "rev"), "nope"));
}

#[test]
fn rename_follows_to_cortadis() {
    let (shared, d, agent) = linked(|_| {});
    let i = d
        .client()
        .call::<AgentUpdate>(&UpdateParams {
            name: "rev".into(),
            patch: AgentPatch {
                name: Some("reviewer".into()),
                ..Default::default()
            },
        })
        .unwrap();
    assert_eq!(i.spec.name, "reviewer");
    let c = i.cortadis.unwrap();
    assert_eq!(
        (c.id.as_str(), c.handle.as_str()),
        (agent.as_str(), "@ada/reviewer")
    );
    let renames = calls(&shared, "PATCH", "/v1/agents/me");
    assert_eq!(renames.len(), 1);
    assert_eq!(renames[0]["name"], "reviewer");
}

#[test]
fn rm_unbinds_and_keeps_the_cortadis_agent_unless_retired() {
    let (shared, d, agent) = linked(|_| {});
    d.client()
        .call::<AgentRm>(&RmParams {
            name: "rev".into(),
            retire: false,
        })
        .unwrap();
    assert!(
        d.client()
            .call::<AgentGet>(&NameParams { name: "rev".into() })
            .is_err()
    );
    assert_eq!(
        calls(&shared, "DELETE", &format!("/v1/agents/{agent}/machine")).len(),
        1
    );
    {
        let f = shared.lock().unwrap();
        assert!(f.agent.is_some() && !f.retired && f.bound.is_none());
    }
    wait_for(20, || (!frames(&shared, "detach").is_empty()).then_some(()));

    // Made again: the same Cortadis agent, bound here again.
    let spec = AgentSpec::new("rev", "fake", d.project("rev"));
    let i = d
        .client()
        .call::<AgentCreate>(&CreateParams {
            spec,
            move_here: false,
        })
        .unwrap();
    assert_eq!(i.cortadis.unwrap().id, agent);
    assert_eq!(shared.lock().unwrap().bound.as_deref(), Some("ada-mbp"));

    // --retire: gone on Cortadis too.
    d.client()
        .call::<AgentRm>(&RmParams {
            name: "rev".into(),
            retire: true,
        })
        .unwrap();
    assert_eq!(
        calls(&shared, "DELETE", &format!("/v1/agents/{agent}")).len(),
        1
    );
    assert!(shared.lock().unwrap().retired);
}

#[test]
fn agents_from_before_are_linked_on_start() {
    let (shared, http_port, ws_port) = start_fake();
    let (home, creds) = fake_home(http_port, ws_port, true);
    // Made while the link was off: only on this machine.
    let d = TestDaemon::start_in(home);
    let mut spec = AgentSpec::new("old", "fake", d.project("old"));
    spec.rooms = vec!["#eng".into()];
    let made = d
        .client()
        .call::<AgentCreate>(&CreateParams {
            spec,
            move_here: false,
        })
        .unwrap();
    assert!(made.cortadis.is_none());
    let (home, _) = d.stop();

    // The link finds or creates it by name, puts it in its rooms, attaches.
    let d = start_linked(home, &creds);
    let c = wait_for(20, || info(&d, "old").cortadis);
    let (id, handle) = shared.lock().unwrap().agent.clone().unwrap();
    assert_eq!(
        (c.id.as_str(), c.handle.as_str()),
        (id.as_str(), handle.as_str())
    );
    assert_eq!(handle, "@ada/old");
    let eng = shared.lock().unwrap().room.clone();
    assert_eq!(shared.lock().unwrap().members, std::slice::from_ref(&eng));
    wait_for(20, || {
        frames(&shared, "subscribe")
            .iter()
            .any(|f| f["room"] == eng.as_str())
            .then_some(())
    });
    assert!(has_room(&info(&d, "old"), "eng"));
}

#[test]
fn an_outside_request_follows_the_trust_policy() {
    let (shared, d, agent) = linked(|s| s.trust.outside = TrustAction::Deny);
    let req = request(&shared.lock().unwrap(), "hello from outside");
    let mut frame = request_frame(&agent, &req);
    frame[wire::ORIGIN_KEY] = json!("outside");
    push(&shared, frame);

    // Refused before the session sees it; the request is declined with why.
    let req_id = req["id"].as_str().unwrap().to_string();
    wait_for(30, || {
        (statuses(&shared, &req_id).last().map(String::as_str) == Some("declined")).then_some(())
    });
    let posts = calls(&shared, "POST", &format!("/v1/requests/{req_id}"));
    let note = posts.last().unwrap()["note"].as_str().unwrap();
    assert!(note.contains("refuses requests from outside"), "{note}");
    let log = agent_log(&d);
    assert!(!log.contains("> [@ada] hello from outside"), "{log}");
    assert!(
        log.contains("-- trust: refused a prompt from @ada (outside)"),
        "{log}"
    );
}

/// The harness session calls Cortadis tools through the local MCP proxy and
/// arrives as its agent, with the agent token it never holds.
fn mcp_as_the_agent(http: bool) {
    let (shared, d, _) = linked(|s| {
        if http {
            s.env.insert("FAKE_ACP_MCP_HTTP".into(), "1".into());
        }
    });
    d.client()
        .call::<AgentPrompt>(&PromptParams {
            name: "rev".into(),
            text: "mcp tools/list".into(),
            queue: true,
            ..Default::default()
        })
        .unwrap();
    let log = wait_for(30, || Some(agent_log(&d)).filter(|l| l.contains("mcp: ")));
    let want = if http {
        "mcp: http 200 "
    } else {
        "mcp: stdio "
    };
    assert!(log.contains(want), "{log}");
    assert!(
        log.contains(r#""result":{"as":"agent","method":"tools/list"}"#),
        "{log}"
    );
    assert!(!log.contains(AGENT_TOKEN), "{log}");
    let mcp: Vec<_> = calls(&shared, "POST", "/mcp");
    assert_eq!(mcp.len(), 1);
    assert_eq!(mcp[0]["method"], "tools/list");
}

#[test]
fn a_session_uses_cortadis_tools_over_http_as_its_agent() {
    mcp_as_the_agent(true);
}

#[test]
fn a_session_uses_cortadis_tools_over_stdio_as_its_agent() {
    mcp_as_the_agent(false);
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

/// A text message in #eng, pushed to the agent's socket. `from` None is a
/// new person; `origin` is how the server sees the sender. The real server's
/// machine socket sends it on every message from someone else, mentions or not.
fn say(
    shared: &Shared,
    agent: &str,
    from: Option<&str>,
    handle: &str,
    words: &str,
    mentions: &[&str],
    origin: &str,
) -> String {
    let (room, seq, person) = {
        let mut f = shared.lock().unwrap();
        f.seq += 1;
        (f.room.clone(), f.seq, f.person_id.clone())
    };
    let id = MessageId::new().to_string();
    let agent_id: AgentId = agent.parse().unwrap();
    let mut frame = wire::scope(
        json!({"op": "event", "message": {
            "v": 1, "id": id, "room": room,
            "from": from.map(str::to_string).unwrap_or(person), "from_handle": handle,
            "type": "text", "trust": "connected", "mentions": mentions,
            "seq": seq, "at": "2026-12-28T09:01:00Z", "summary": words,
            "body": {"text": words},
        }}),
        &agent_id,
    );
    frame[wire::ORIGIN_KEY] = json!(origin);
    push(shared, frame);
    id
}

/// The agent's session log as `agent.logs` returns it (stored encrypted).
fn agent_log(d: &TestDaemon) -> String {
    agent_log_of(d, "rev")
}

fn agent_log_of(d: &TestDaemon, name: &str) -> String {
    d.client()
        .call::<AgentLogs>(&LogsParams {
            name: name.into(),
            follow: false,
            tail: None,
        })
        .map(|r| r.lines.join("\n"))
        .unwrap_or_default()
}

/// The daemon log's info lines.
fn info_lines(d: &TestDaemon) -> Vec<String> {
    std::fs::read_to_string(d.home.0.join("logs/daemon.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["level"] == "info")
        .filter_map(|v| v["msg"].as_str().map(str::to_string))
        .collect()
}

/// Wait until both the session log and the daemon's info log say a message
/// from `by` in #eng was dropped for `why`, exactly `n` times each.
fn dropped(d: &TestDaemon, by: &str, why: &str, n: usize) {
    let line = format!("dropped message from {by} in #eng: {why}");
    let counts = wait_for(20, || {
        let session = agent_log(d)
            .lines()
            .filter(|l| l.starts_with(&format!("-- {line}")))
            .count();
        let daemon = info_lines(d)
            .iter()
            .filter(|l| l.starts_with(&format!("cortadis link: rev: {line}")))
            .count();
        (session >= n && daemon >= n).then_some((session, daemon))
    });
    assert_eq!(counts, (n, n), "{line}\n{}", agent_log(d));
}

fn posts(shared: &Shared) -> Vec<String> {
    let room = shared.lock().unwrap().room.clone();
    calls(shared, "POST", &format!("/v1/rooms/{room}/messages"))
        .iter()
        .map(|b| b["body"]["text"].as_str().unwrap_or("").to_string())
        .collect()
}

/// Wait until the session has ended `n` turns.
fn turns_ended(d: &TestDaemon, n: usize) -> String {
    wait_for(30, || {
        let log = agent_log(d);
        (log.matches("-- turn ended").count() >= n).then_some(log)
    })
}

/// Wait until the log says `n` turns passed.
fn passed_lines(d: &TestDaemon, n: usize) -> String {
    wait_for(10, || {
        let log = agent_log(d);
        (log.matches("-- passed in #eng: nothing posted").count() >= n).then_some(log)
    })
}

fn state(d: &TestDaemon) -> AgentState {
    d.client()
        .call::<AgentGet>(&NameParams { name: "rev".into() })
        .unwrap()
        .state
}

/// `linked`, with the agent's session running (heard messages reach only a
/// running session).
fn listening(tweak: impl FnOnce(&mut AgentSpec)) -> (Shared, TestDaemon, String) {
    let (shared, d, agent) = linked(tweak);
    d.client()
        .call::<AgentRun>(&RunParams {
            name: "rev".into(),
            ..Default::default()
        })
        .unwrap();
    wait_for(30, || (state(&d) == AgentState::Running).then_some(()));
    (shared, d, agent)
}

/// Longer than the debounce, to show nothing more happens.
fn settle() {
    std::thread::sleep(cortadisd::link::DEBOUNCE + std::time::Duration::from_millis(1500));
}

#[test]
fn a_plain_room_message_is_heard_and_a_relevant_reply_posts() {
    let (shared, d, agent) = listening(|_| {});
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "first, some context",
        &[],
        "owner",
    );
    say(&shared, &agent, None, "@bob", "CI is red again", &[], "org");
    let reply = wait_for(30, || {
        posts(&shared).into_iter().find(|t| t.starts_with("echo: "))
    });
    // One prompt for both (debounced), framed as not addressed, least
    // trusted origin first, with the pass instructions.
    let log = agent_log(&d);
    assert_eq!(log.matches("> [@ada, @bob]").count(), 1, "{log}");
    assert!(
        log.contains("New messages in #eng, not addressed to you:"),
        "{log}"
    );
    assert!(log.contains("@bob: CI is red again"), "{log}");
    assert!(log.contains("call the cortadis `pass` tool"), "{log}");
    assert!(log.contains("reply with exactly PASS"), "{log}");
    assert!(reply.contains("CI is red again"), "{reply}");
    // No working status for a heard message.
    assert!(frames(&shared, "typing").is_empty());
    // Both logs say what the turn posted.
    let id = shared.lock().unwrap().posted[0].clone();
    let outcome = format!("\"CI is red again\" ended (end_turn); posted {id} in #eng");
    wait_for(10, || agent_log(&d).contains(&outcome).then_some(()));
    assert!(info_lines(&d).iter().any(|l| l.contains(&outcome)));

    // The next one alone, with the earlier ones as context.
    say(&shared, &agent, None, "@ada", "thanks all", &[], "owner");
    turns_ended(&d, 2);
    let log = agent_log(&d);
    assert!(
        log.contains("thanks all\n\n(@ada said this in #eng, not addressed to you.)"),
        "{log}"
    );
    assert!(
        log.contains(
            "Earlier in #eng, oldest first:\n@ada: first, some context\n@bob: CI is red again"
        ),
        "{log}"
    );
}

#[test]
fn a_pass_posts_nothing() {
    let (shared, d, agent) = listening(|_| {});
    // Through the `pass` tool: the proxy forwards it, answers it as passed
    // although the leads room had no thread to give up, and the turn posts
    // nothing.
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "pass on this one",
        &[],
        "owner",
    );
    turns_ended(&d, 1);
    // The link writes its line just after the turn ends.
    let log = passed_lines(&d, 1);
    assert!(log.contains("-- pass: rev passed in eng"), "{log}");
    assert!(
        log.contains("mcp: http 200") || log.contains("mcp: stdio"),
        "{log}"
    );
    assert!(log.contains("Passed. Nothing is posted"), "{log}");
    assert!(log.contains("-- passed in #eng: nothing posted"), "{log}");
    assert!(info_lines(&d).iter().any(|l| {
        l.contains("passed on \"pass on this one\" in #eng (the pass tool); nothing posted")
    }));
    let mcp = calls(&shared, "POST", "/mcp");
    assert_eq!(mcp.len(), 1);
    assert_eq!(mcp[0]["params"]["name"], "pass");

    // Through the sentinel, for harnesses without tools.
    say(&shared, &agent, None, "@ada", "reply PASS", &[], "owner");
    turns_ended(&d, 2);
    let log = passed_lines(&d, 2);
    assert_eq!(
        log.matches("-- passed in #eng: nothing posted").count(),
        2,
        "{log}"
    );
    settle();
    assert!(posts(&shared).is_empty(), "{:?}", posts(&shared));
}

/// Wait for post number `n` (0-based) in #eng.
fn post_no(shared: &Shared, n: usize) -> String {
    wait_for(30, || posts(shared).get(n).cloned())
}

/// The bug from the field: after one pass, the link's own "-- passed in
/// #room" line was taken for the next turn's pass, so every reply after it
/// (heard or mentioned) was dropped as a pass and nothing was posted.
#[test]
fn replies_post_after_a_pass_mentions_and_plain_messages_alike() {
    let (shared, d, agent) = listening(|_| {});
    // A legitimate pass on a plain message: nothing posted.
    say(&shared, &agent, None, "@ada", "reply PASS", &[], "owner");
    turns_ended(&d, 1);
    passed_lines(&d, 1);

    // A plain message that gets a text reply posts it.
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "reply Yes, I'm here. Your messages reach me as text.",
        &[],
        "owner",
    );
    assert_eq!(
        post_no(&shared, 0),
        "Yes, I'm here. Your messages reach me as text."
    );

    // Pass again, then a mention that gets a text reply posts it.
    say(&shared, &agent, None, "@ada", "reply PASS", &[], "owner");
    turns_ended(&d, 3);
    passed_lines(&d, 2);
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "reply on it",
        &[&agent],
        "owner",
    );
    assert_eq!(post_no(&shared, 1), "on it");

    // A reply after a tool call posts only the text after it.
    assert_eq!(
        streamed_reply(
            &shared,
            &agent,
            &[Some("Let me check.\n"), None, Some("Found it.")]
        ),
        "Found it."
    );

    // The pass tool, then a plain reply: posted.
    say(&shared, &agent, None, "@ada", "pass now", &[], "owner");
    passed_lines(&d, 3);
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "reply still here",
        &[],
        "owner",
    );
    assert_eq!(post_no(&shared, 3), "still here");
    let log = agent_log(&d);
    assert_eq!(
        log.matches("-- passed in #eng: nothing posted").count(),
        3,
        "{log}"
    );
    settle();
    assert_eq!(posts(&shared).len(), 4, "{:?}", posts(&shared));
}

/// A session stopped mid-turn and started again posts its next reply, and
/// only that reply: nothing left over from the turn that never ended.
#[test]
fn a_restarted_session_still_posts_its_reply() {
    use cortadis_daemon_protocol::methods::AgentStop;
    let (shared, d, agent) = listening(|_| {});
    say(&shared, &agent, None, "@ada", "slow", &[&agent], "owner");
    // Mid-turn: "working" is said, the turn has not ended.
    wait_for(30, || {
        info(&d, "rev")
            .session
            .is_some_and(|s| s.busy)
            .then_some(())
    });
    d.client()
        .call::<AgentStop>(&NameParams { name: "rev".into() })
        .unwrap();
    wait_for(30, || (state(&d) != AgentState::Running).then_some(()));
    d.client()
        .call::<AgentRun>(&RunParams {
            name: "rev".into(),
            ..Default::default()
        })
        .unwrap();
    wait_for(30, || (state(&d) == AgentState::Running).then_some(()));
    let before = posts(&shared).len();
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "reply back again",
        &[&agent],
        "owner",
    );
    assert_eq!(post_no(&shared, before), "back again");
    // A plain message in the restarted session posts too.
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "reply and heard",
        &[],
        "owner",
    );
    assert_eq!(post_no(&shared, before + 1), "and heard");
}

/// Words said to whoever is listening may be answered; the agent's name or
/// harness in them is a mention; chatter between others is still not
/// addressed.
#[test]
fn messages_to_whoever_is_listening_may_be_answered() {
    let (shared, d, agent) = listening(|_| {});
    let bob = PersonId::new().to_string();
    // A greeting or a question to the room.
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "Hello, can you hear me?",
        &[],
        "owner",
    );
    let log = turns_ended(&d, 1);
    assert!(
        log.contains(
            "Hello, can you hear me?\n\n(@ada said this in #eng, to whoever is listening.)"
        ),
        "{log}"
    );
    assert!(log.contains("so you may answer. Keep it brief"), "{log}");
    assert!(!log.contains("You are the only agent"), "{log}");
    assert!(log.contains("reply with exactly PASS"), "{log}");

    // Said to someone else: not addressed, even as a question.
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "@bob did you push?",
        &[&bob],
        "owner",
    );
    let log = turns_ended(&d, 2);
    assert!(
        log.contains("@bob did you push?\n\n(@ada said this in #eng, not addressed to you.)"),
        "{log}"
    );
    assert!(log.contains("but nobody asked you"), "{log}");

    // Its name or harness in the words is a mention.
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "Rev, can you look",
        &[],
        "owner",
    );
    let log = turns_ended(&d, 3);
    assert!(
        log.contains("Rev, can you look\n\n(@ada mentioned you in #eng."),
        "{log}"
    );
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "the Fake agent should answer",
        &[],
        "owner",
    );
    let log = turns_ended(&d, 4);
    assert!(
        log.contains("the Fake agent should answer\n\n(@ada mentioned you in #eng."),
        "{log}"
    );
    // ...but a word that only contains it is not.
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "reviewing the logs now",
        &[],
        "owner",
    );
    let log = turns_ended(&d, 5);
    assert!(
        log.contains("reviewing the logs now\n\n(@ada said this in #eng, not addressed to you.)"),
        "{log}"
    );

    // The only agent in the room: whatever is not aimed at someone else is
    // said to it, and it is told so.
    shared.lock().unwrap().alone = true;
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "the build is green now",
        &[],
        "owner",
    );
    let log = turns_ended(&d, 6);
    assert!(
        log.contains(
            "the build is green now\n\n(@ada said this in #eng, to whoever is listening.)"
        ),
        "{log}"
    );
    assert!(log.contains("You are the only agent in #eng."), "{log}");
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "@bob lunch",
        &[&bob],
        "owner",
    );
    let log = turns_ended(&d, 7);
    assert!(
        log.contains("@bob lunch\n\n(@ada said this in #eng, not addressed to you.)"),
        "{log}"
    );
}

#[test]
fn messages_during_a_turn_become_one_prompt_when_it_ends() {
    let (shared, d, agent) = linked(|_| {});
    d.client()
        .call::<AgentPrompt>(&PromptParams {
            name: "rev".into(),
            text: "slow".into(),
            queue: true,
            ..Default::default()
        })
        .unwrap();
    wait_for(30, || {
        d.client()
            .call::<AgentGet>(&NameParams { name: "rev".into() })
            .ok()
            .and_then(|i| i.session)
            .is_some_and(|s| s.busy)
            .then_some(())
    });
    for w in ["one", "two", "three"] {
        say(&shared, &agent, None, "@ada", w, &[], "owner");
    }
    settle();
    // Still mid-turn: nothing heard yet.
    assert!(
        !agent_log(&d).contains("not addressed"),
        "{}",
        agent_log(&d)
    );
    d.client()
        .call::<AgentCancel>(&NameParams { name: "rev".into() })
        .unwrap();
    let log = turns_ended(&d, 2);
    assert_eq!(log.matches("> [@ada] New messages").count(), 1, "{log}");
    assert!(log.contains("@ada: one\n@ada: two\n@ada: three"), "{log}");
    wait_for(10, || {
        posts(&shared).into_iter().find(|t| t.starts_with("echo: "))
    });
}

#[test]
fn own_messages_are_ignored_and_agent_loops_are_capped() {
    let (shared, d, agent) = listening(|_| {});
    let other = AgentId::new().to_string();
    // The agent's own message: context, never a prompt.
    say(
        &shared,
        &agent,
        Some(&agent),
        "@ada/rev",
        "my own words",
        &[],
        "owner",
    );
    // Four agent messages in a row (its own counts): only two more are heard.
    for w in ["bot one", "bot two", "bot three"] {
        say(&shared, &agent, Some(&other), "@zed/bot", w, &[], "owner");
    }
    let log = turns_ended(&d, 1);
    assert_eq!(log.matches("> [@zed/bot] New messages").count(), 1, "{log}");
    assert!(
        log.contains("@zed/bot: bot one\n@zed/bot: bot two"),
        "{log}"
    );
    assert!(!log.contains("@zed/bot: bot three"), "{log}");
    assert!(!log.contains("] my own words"), "{log}");
    assert!(log.contains("@ada/rev (you): my own words"), "{log}");
    dropped(&d, "@ada/rev", "own message", 1);
    dropped(
        &d,
        "@zed/bot",
        "agent-loop cap (4 agent messages in a row)",
        1,
    );

    // A mention from an agent still arrives.
    say(
        &shared,
        &agent,
        Some(&other),
        "@zed/bot",
        "over to you",
        &[&agent],
        "owner",
    );
    let log = turns_ended(&d, 2);
    assert!(
        log.contains("over to you\n\n(@zed/bot mentioned you in #eng."),
        "{log}"
    );

    // A person speaks: agents are heard again.
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "people are back",
        &[],
        "owner",
    );
    say(
        &shared,
        &agent,
        Some(&other),
        "@zed/bot",
        "bot four",
        &[],
        "owner",
    );
    let log = turns_ended(&d, 3);
    assert!(
        log.contains("@ada: people are back\n@zed/bot: bot four"),
        "{log}"
    );
}

#[test]
fn listen_mentions_keeps_the_old_behavior() {
    let (shared, d, agent) = listening(|s| s.listen = Listen::Mentions);
    say(&shared, &agent, None, "@ada", "chatter", &[], "owner");
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "rev, a question",
        &[&agent],
        "owner",
    );
    let log = turns_ended(&d, 1);
    assert!(log.contains("> [@ada] rev, a question"), "{log}");
    settle();
    let log = agent_log(&d);
    assert!(!log.contains("not addressed"), "{log}");
    assert_eq!(log.matches("-- turn ended").count(), 1, "{log}");
    assert_eq!(posts(&shared).len(), 1);
    dropped(&d, "@ada", "listen=mentions", 1);
}

#[test]
fn outside_messages_are_dropped_unless_they_address_the_agent() {
    // The default policy asks before outside work: a plain outside message
    // must not even ask.
    let (shared, d, agent) = listening(|_| {});
    say(
        &shared,
        &agent,
        None,
        "@eve",
        "hello from outside",
        &[],
        "outside",
    );
    settle();
    let decisions = |d: &TestDaemon| {
        d.client()
            .call::<DecisionList>(&DecisionListParams::default())
            .unwrap()
    };
    assert!(decisions(&d).is_empty());
    assert!(
        !agent_log(&d).contains("hello from outside"),
        "{}",
        agent_log(&d)
    );

    // In a batch with an owner message: only the owner's is heard, and the
    // outside words are not context either.
    say(&shared, &agent, None, "@eve", "again", &[], "outside");
    say(&shared, &agent, None, "@ada", "me too", &[], "owner");
    let log = turns_ended(&d, 1);
    assert!(log.contains("> [@ada] me too\n\n(@ada said this"), "{log}");
    dropped(&d, "@eve", "outside origin", 2);
    // Only the drop lines name the outside sender.
    assert!(
        !log.lines()
            .any(|l| l.contains("@eve") && !l.starts_with("-- dropped message from @eve")),
        "{log}"
    );
    assert!(decisions(&d).is_empty());

    // An outside mention still goes through the trust policy.
    say(
        &shared,
        &agent,
        None,
        "@eve",
        "rev, help me",
        &[&agent],
        "outside",
    );
    let pending = wait_for(30, || {
        let l = decisions(&d);
        (!l.is_empty()).then_some(l)
    });
    assert!(
        pending[0].prompt.contains("@eve (outside)"),
        "{}",
        pending[0].prompt
    );
    assert_eq!(posts(&shared).len(), 1, "{:?}", posts(&shared));

    // Denied: the logs say so.
    let id = pending[0].id.clone();
    d.client()
        .call::<DecisionAnswer>(&DecisionAnswerParams {
            id: id.clone(),
            option: Some("deny".into()),
            text: None,
            via: "cli".into(),
        })
        .unwrap();
    dropped(&d, "@eve", &format!("trust refused ({id} not allowed)"), 1);
}

#[test]
fn plain_messages_never_start_a_stopped_agent() {
    let (shared, d, agent) = linked(|_| {});
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "while you were away",
        &[],
        "owner",
    );
    settle();
    assert_ne!(state(&d), AgentState::Running);
    dropped(&d, "@ada", "agent not running (Created)", 1);
    assert!(
        !agent_log(&d).contains("while you were away"),
        "{}",
        agent_log(&d)
    );

    // A mention starts it, with what it missed as context.
    say(
        &shared,
        &agent,
        None,
        "@ada",
        "rev, you there?",
        &[&agent],
        "owner",
    );
    let log = turns_ended(&d, 1);
    assert!(log.contains("> [@ada] rev, you there?"), "{log}");
    assert!(
        log.contains("Earlier in #eng, oldest first:\n@ada: while you were away"),
        "{log}"
    );
    assert_eq!(log.matches("not addressed to you").count(), 0, "{log}");
}

/// History replayed on joining and a refusal by the trust policy are logged
/// with the room and sender, without the message's words.
#[test]
fn history_and_trust_refusals_are_logged() {
    let (shared, d, agent) = listening(|s| s.trust.org = TrustAction::Deny);
    shared
        .lock()
        .unwrap()
        .history
        .push(("@old".into(), "ancient words".into()));
    d.client()
        .call::<AgentJoin>(&RoomParams {
            name: "rev".into(),
            room: "#ops".into(),
        })
        .unwrap();
    let line = "dropped message from @old in #ops: history replay";
    let log = wait_for(20, || {
        let log = agent_log(&d);
        log.contains(&format!("-- {line}")).then_some(log)
    });
    assert!(!log.contains("ancient words"), "{log}");
    assert!(info_lines(&d).contains(&format!("cortadis link: rev: {line}")));
    say(&shared, &agent, None, "@bob", "refused words", &[], "org");
    dropped(
        &d,
        "@bob",
        "trust refused (rev's trust policy refuses requests from org)",
        1,
    );
    assert!(
        !agent_log(&d).contains("refused words"),
        "{}",
        agent_log(&d)
    );
    assert!(!info_lines(&d).iter().any(|l| l.contains("refused words")));
}

/// Mention the agent with `chunks`, so the fake agent streams `parts` (a
/// `None` is a tool call), and return the text the reply posted to the room.
fn streamed_reply(shared: &Shared, agent: &str, parts: &[Option<&str>]) -> String {
    let n = posts(shared).len();
    let words = format!("chunks {}", serde_json::to_string(parts).unwrap());
    say(shared, agent, None, "@ada", &words, &[agent], "owner");
    wait_for(30, || posts(shared).get(n).cloned())
}

#[test]
fn a_reply_posts_byte_for_byte_markdown_and_all() {
    let (shared, _d, agent) = listening(|_| {});

    // The reply that lost its fence: a code block with indented lines and
    // asterisks, cut mid-line and right before and after each fence.
    let reply = "I'd commit the at-risk work first, then sort into something like:\n\n```\n~/projects/\n  cortadis/  camus/  kompy/  vennbee/\n  school/       cs-*, lab*, honors_project\n  experiments/  strudel, eye-tracker, test-giff\n  vendor/       iggy, age-viewer\n  archive/\n```\n\nMoving folders can break git worktrees and hardcoded paths, so I'd check those first. Want me to draft an exact move plan?";
    let parts = [
        "I'd commit the at-risk work fi",
        "rst, then sort into something like:\n\n",
        "``",
        "`\n~/projects/\n ",
        " cortadis/  camus/  kompy/  vennbee/\n  school/       cs-",
        "*, lab*, honors_project\n  experiments/  strudel, eye-tracker, test-giff\n",
        "  vendor/       iggy, age-viewer\n  archive/\n",
        "```",
        "\n",
        "\nMoving folders can break git worktrees and hardcoded paths, so I'd check those first.",
        " Want me to draft an exact move plan?",
    ];
    assert_eq!(parts.concat(), reply);
    let parts: Vec<Option<&str>> = parts.into_iter().map(Some).collect();
    assert_eq!(streamed_reply(&shared, &agent, &parts), reply);

    // A reply that ends right after its closing fence.
    let reply = "Here it is:\n\n```rust\n    let x = *y;\n\n    **z** = 1;\n```";
    let parts = [
        "Here it is:\n",
        "\n```",
        "rust\n    let x",
        " = *y;\n\n",
        "    **z** = 1;\n``",
        "`",
    ];
    assert_eq!(parts.concat(), reply);
    let parts: Vec<Option<&str>> = parts.into_iter().map(Some).collect();
    assert_eq!(streamed_reply(&shared, &agent, &parts), reply);

    // Nested backticks inline and a longer fence around a fenced example.
    let reply =
        "Use ``a `b` c`` or `` ` `` inline.\n\n````md\n```\n  *not emphasis*\n```\n````\nDone.";
    let parts = [
        "Use ``a `b",
        "` c`` or `` ` `",
        "` inline.\n\n``",
        "``md\n```\n  *not",
        " emphasis*\n```\n````\nDone.",
    ];
    assert_eq!(parts.concat(), reply);
    let parts: Vec<Option<&str>> = parts.into_iter().map(Some).collect();
    assert_eq!(streamed_reply(&shared, &agent, &parts), reply);

    // Narration before a tool call is not the reply; the blank lines around
    // the reply are dropped, its indentation kept.
    let posted = streamed_reply(
        &shared,
        &agent,
        &[
            Some("Let me look.\n"),
            None,
            Some("\n    indented first\n"),
            Some("second\n\n"),
        ],
    );
    assert_eq!(posted, "    indented first\nsecond");
}

/// Wait until the agent log has `n` MCP replies.
fn mcp_replies(d: &TestDaemon, n: usize) -> String {
    wait_for(60, || {
        let log = agent_log(d);
        (log.matches("mcp: ").count() >= n).then_some(log)
    })
}

fn prompt(d: &TestDaemon, text: &str) {
    d.client()
        .call::<AgentPrompt>(&PromptParams {
            name: "rev".into(),
            text: text.into(),
            queue: true,
            ..Default::default()
        })
        .unwrap();
}

/// cortadis-com/cortadis#390: the proxy keeps one upstream client for the
/// daemon's lifetime, so tool calls (each from a new stdio shim) share one
/// kept-alive connection to the API, and each call's upstream time is in
/// the debug log.
#[test]
fn tool_calls_share_one_kept_alive_upstream_connection() {
    let (shared, d, _) = linked(|_| {});
    for n in 1..=3 {
        prompt(&d, "mcp tools/list");
        mcp_replies(&d, n);
    }
    assert_eq!(calls(&shared, "POST", "/mcp").len(), 3);
    let conns: std::collections::BTreeSet<u64> = shared
        .lock()
        .unwrap()
        .http_conns
        .iter()
        .filter(|(p, _)| p == "/mcp")
        .map(|(_, c)| *c)
        .collect();
    assert_eq!(conns.len(), 1, "{conns:?}");
    let daemon_log = std::fs::read_to_string(d.home.0.join("logs/daemon.log")).unwrap();
    assert_eq!(
        daemon_log
            .matches("mcp proxy: rev: tools/list -> 200 in ")
            .count(),
        3,
        "{daemon_log}"
    );
}

fn raw_post(sock: &std::path::Path, secret: &str) -> std::io::Result<String> {
    use std::io::{Read, Write};
    let mut s = std::os::unix::net::UnixStream::connect(sock)?;
    let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
    write!(
        s,
        "POST /mcp HTTP/1.1\r\nauthorization: Bearer {secret}\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut out = String::new();
    s.read_to_string(&mut out)?;
    Ok(out)
}

/// cortadis-com/daemon#31: with network none the session reaches Cortadis
/// tools through its own unix socket and nothing else; the socket takes
/// only its session's secret and goes when the session ends.
#[test]
fn a_network_none_session_calls_tools_over_its_own_socket() {
    use cortadis_daemon_protocol::agent::{Isolation, Network};
    use cortadis_daemon_protocol::methods::AgentStop;
    use std::os::unix::fs::PermissionsExt;
    let (shared, d, _) = linked(|s| {
        s.isolation = Isolation::Process;
        s.network = Network::None;
    });
    prompt(&d, "mcp tools/list");
    let log = mcp_replies(&d, 1);
    assert!(log.contains("mcp: stdio "), "{log}");
    assert!(
        log.contains(r#""result":{"as":"agent","method":"tools/list"}"#),
        "{log}"
    );
    assert!(
        log.contains("Cortadis tools over the session's unix socket"),
        "{log}"
    );
    assert_eq!(calls(&shared, "POST", "/mcp").len(), 1);

    // Any other network still fails, even to a port on this machine.
    let open = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = open.local_addr().unwrap().port();
    prompt(&d, &format!("connect 127.0.0.1:{port}"));
    let log = wait_for(30, || {
        let l = agent_log(&d);
        l.contains("connect: ").then_some(l)
    });
    assert!(log.contains("connect: failed"), "{log}");

    // The socket: private, and only for this session's secret.
    let session = info(&d, "rev").session.unwrap().id;
    let dir = d.home.0.join(format!("mcp/rev/{session}"));
    let sock = dir.join("sock");
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&sock), 0o600);
    let refused = raw_post(&sock, "another-sessions-secret").unwrap();
    assert!(refused.starts_with("HTTP/1.1 401"), "{refused}");
    assert_eq!(calls(&shared, "POST", "/mcp").len(), 1);

    // Gone with the session.
    d.client()
        .call::<AgentStop>(&NameParams { name: "rev".into() })
        .unwrap();
    wait_for(30, || (!dir.exists()).then_some(()));
    assert!(raw_post(&sock, "x").is_err());
}

/// A tier 2 session (Docker on Linux) calls Cortadis tools through the
/// in-image shim, over the bind-mounted session socket, with network none.
#[cfg(target_os = "linux")]
#[test]
fn a_tier_2_session_calls_tools_over_its_socket() {
    use cortadis_daemon_protocol::agent::{Isolation, Mount, Network, VmBackend};
    use cortadis_daemon_protocol::methods::AgentStop;
    if !docker_ok() {
        return;
    }
    let (shared, d, _) = linked(|s| {
        s.isolation = Isolation::Vm;
        s.vm_backend = VmBackend::Docker;
        s.network = Network::None;
        // The fake harness is a host binary, mounted in.
        s.mounts.push(Mount {
            path: fake_agent().to_string(),
            read_only: true,
        });
    });
    prompt(&d, "mcp tools/list");
    let log = wait_for(300, || {
        let l = agent_log(&d);
        l.contains("mcp: ").then_some(l)
    });
    assert!(
        log.contains(r#""result":{"as":"agent","method":"tools/list"}"#),
        "{log}"
    );
    assert_eq!(calls(&shared, "POST", "/mcp").len(), 1);
    let sb = info(&d, "rev").session.unwrap().sandbox.unwrap();
    assert_eq!(sb.isolation, Isolation::Vm);
    d.client()
        .call::<AgentStop>(&NameParams { name: "rev".into() })
        .unwrap();
}

/// cortadis-com/daemon#31, Docker on macOS (a local check on OrbStack):
/// unix sockets do not cross into the VM, so an HTTP harness in the
/// container reaches the MCP endpoint at host.docker.internal (network
/// full) or through the proxy sidecar (allowlist). The fake harness must be
/// a Linux build: set CORTADIS_TEST_LINUX_FAKE_AGENT to one (for example
/// `cargo build -p fake-acp-agent` in a rust container).
#[cfg(target_os = "macos")]
#[test]
fn a_tier_2_session_on_a_mac_calls_tools_over_http() {
    use cortadis_daemon_protocol::agent::{Isolation, Mount, Network, VmBackend};
    use cortadis_daemon_protocol::methods::AgentStop;
    let Ok(linux_agent) = std::env::var("CORTADIS_TEST_LINUX_FAKE_AGENT") else {
        eprintln!("CORTADIS_TEST_LINUX_FAKE_AGENT is not set: skipping");
        return;
    };
    if !docker_ok() {
        return;
    }
    for (name, network) in [("macfull", Network::Full), ("macallow", Network::Allowlist)] {
        let (shared, http_port, ws_port) = start_fake();
        let (home, creds) = fake_home(http_port, ws_port, true);
        let config = std::fs::read_to_string(home.0.join("daemon.toml"))
            .unwrap()
            .replace(fake_agent(), &linux_agent);
        home.write("daemon.toml", &config);
        // The fake Cortadis is on this Mac's loopback; the allowlist proxy
        // is not in the way of the daemon's own calls.
        let d = start_linked(home, &creds);
        let mut spec = AgentSpec::new(name, "fake", d.project(name));
        spec.isolation = Isolation::Vm;
        spec.vm_backend = VmBackend::Docker;
        spec.network = network;
        spec.env.insert("FAKE_ACP_MCP_HTTP".into(), "1".into());
        spec.mounts.push(Mount {
            path: linux_agent.clone(),
            read_only: true,
        });
        d.client()
            .call::<AgentCreate>(&CreateParams {
                spec,
                move_here: false,
            })
            .unwrap();
        d.client()
            .call::<AgentPrompt>(&PromptParams {
                name: name.into(),
                text: "mcp tools/list".into(),
                queue: true,
                ..Default::default()
            })
            .unwrap();
        let log = wait_for(300, || {
            Some(agent_log_of(&d, name)).filter(|l| l.contains("mcp: "))
        });
        assert!(log.contains("mcp: http 200 "), "{log}");
        assert!(
            log.contains(r#""result":{"as":"agent","method":"tools/list"}"#),
            "{log}"
        );
        assert_eq!(calls(&shared, "POST", "/mcp").len(), 1);
        d.client()
            .call::<AgentStop>(&NameParams { name: name.into() })
            .unwrap();
    }
}

/// Docker on macOS (OrbStack): network none cannot use host unix sockets
/// or host.docker.internal, so a stdio harness reaches Cortadis tools
/// through the in-image shim and a `docker exec` bridge. Full and
/// allowlist take the same stdio path. The fake harness must be a Linux
/// build: set CORTADIS_TEST_LINUX_FAKE_AGENT.
#[cfg(target_os = "macos")]
#[test]
fn a_tier_2_session_on_a_mac_calls_tools_through_the_shim() {
    use cortadis_daemon_protocol::agent::{Isolation, Mount, Network, VmBackend};
    use cortadis_daemon_protocol::methods::AgentStop;
    let Ok(linux_agent) = std::env::var("CORTADIS_TEST_LINUX_FAKE_AGENT") else {
        eprintln!("CORTADIS_TEST_LINUX_FAKE_AGENT is not set: skipping");
        return;
    };
    if !docker_ok() {
        return;
    }
    for (name, network) in [
        ("macnone", Network::None),
        ("macfullstdio", Network::Full),
        ("macallowstdio", Network::Allowlist),
    ] {
        let (shared, http_port, ws_port) = start_fake();
        let (home, creds) = fake_home(http_port, ws_port, true);
        let config = std::fs::read_to_string(home.0.join("daemon.toml"))
            .unwrap()
            .replace(fake_agent(), &linux_agent);
        home.write("daemon.toml", &config);
        let d = start_linked(home, &creds);
        let mut spec = AgentSpec::new(name, "fake", d.project(name));
        spec.isolation = Isolation::Vm;
        spec.vm_backend = VmBackend::Docker;
        spec.network = network;
        spec.mounts.push(Mount {
            path: linux_agent.clone(),
            read_only: true,
        });
        d.client()
            .call::<AgentCreate>(&CreateParams {
                spec,
                move_here: false,
            })
            .unwrap();
        d.client()
            .call::<AgentPrompt>(&PromptParams {
                name: name.into(),
                text: "mcp tools/list".into(),
                queue: true,
                ..Default::default()
            })
            .unwrap();
        let log = wait_for(300, || {
            Some(agent_log_of(&d, name)).filter(|l| l.contains("mcp: "))
        });
        assert!(log.contains("mcp: stdio "), "{log}");
        assert!(
            log.contains(r#""result":{"as":"agent","method":"tools/list"}"#),
            "{log}"
        );
        assert_eq!(calls(&shared, "POST", "/mcp").len(), 1);
        d.client()
            .call::<AgentStop>(&NameParams { name: name.into() })
            .unwrap();
    }
}

/// A person's message in #eng answering `card`: an action or a reply.
fn on_card(shared: &Shared, agent: &str, card: &str, kind: &str, body: Value, origin: &str) {
    let (room, seq, person) = {
        let mut f = shared.lock().unwrap();
        f.seq += 1;
        (f.room.clone(), f.seq, f.person_id.clone())
    };
    let agent_id: AgentId = agent.parse().unwrap();
    let mut frame = wire::scope(
        json!({"op": "event", "message": {
            "v": 1, "id": MessageId::new(), "room": room,
            "from": person, "from_handle": "@ada",
            "type": kind, "correlation_id": card, "trust": "connected",
            "seq": seq, "at": "2026-12-28T09:01:00Z", "summary": "answer",
            "body": body,
        }}),
        &agent_id,
    );
    frame[wire::ORIGIN_KEY] = json!(origin);
    push(shared, frame);
}

/// The next decision card posted in #eng after `before` posts.
fn next_card(shared: &Shared, before: usize) -> (String, Value) {
    let room = shared.lock().unwrap().room.clone();
    let msgs = format!("/v1/rooms/{room}/messages");
    let body = wait_for(30, || {
        calls(shared, "POST", &msgs)
            .into_iter()
            .skip(before)
            .find(|b| {
                b["client_id"]
                    .as_str()
                    .is_some_and(|c| c.starts_with("decision:"))
            })
    });
    let id = shared.lock().unwrap().card.clone().unwrap();
    (id, body)
}

fn post_count(shared: &Shared) -> usize {
    posts(shared).len()
}

#[test]
fn a_permission_card_keeps_the_command_out_of_its_body() {
    let (shared, d, agent) = linked(|_| {});
    let req = request(&shared.lock().unwrap(), "permission to clean the build");
    push(&shared, request_frame(&agent, &req));
    let (card, draft) = next_card(&shared, 0);
    let workdir = info(&d, "rev").spec.dir;
    let home = std::env::var("HOME").unwrap_or_default();
    let cwd = match std::path::Path::new(&workdir).strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => workdir.clone(),
    };
    assert_eq!(
        draft["body"],
        json!({
            "block": "approval",
            "command": "rm -rf build",
            "body": "Run a command on ada-mbp",
            "action": "Run a command",
            "kind": "execute",
            "agent": "rev",
            "machine": "ada-mbp",
            "cwd": cwd,
        })
    );
    serde_json::from_value::<rtp::MessageDraft>(draft)
        .unwrap()
        .validate()
        .unwrap();
    on_card(
        &shared,
        &agent,
        &card,
        "action",
        json!({"action": "deny"}),
        "owner",
    );
    turns_ended(&d, 1);

    let before = post_count(&shared);
    let req = request(&shared.lock().unwrap(), "edit the notes");
    push(&shared, request_frame(&agent, &req));
    let (_, draft) = next_card(&shared, before);
    assert_eq!(draft["body"]["body"], "Edit notes.txt on ada-mbp");
}

#[test]
fn plans_and_questions_are_answered_in_the_room_once() {
    let (shared, d, agent) = linked(|_| {});
    let mut c = d.client();

    // A plan becomes an approval card; the owner approves it there.
    let before = post_count(&shared);
    let req = request(&shared.lock().unwrap(), "propose a cache");
    push(&shared, request_frame(&agent, &req));
    let (card, body) = next_card(&shared, before);
    assert_eq!(body["body"]["block"], "approval");
    assert_eq!(body["body"]["command"], "1. Add a cache\n2. Test it");
    assert!(
        body["body"]["body"]
            .as_str()
            .unwrap()
            .contains("reply to this card with what to change"),
        "{body}"
    );
    on_card(
        &shared,
        &agent,
        &card,
        "action",
        json!({"action": "approve"}),
        "owner",
    );
    let log = turns_ended(&d, 1);
    assert!(log.contains("plan: exit-plan-default"), "{log}");
    assert!(log.contains(": yes by @ada via room:#eng"), "{log}");

    // A reply to the card is the changes: rejected, then revised.
    let before = post_count(&shared);
    let req = request(&shared.lock().unwrap(), "propose a cache");
    push(&shared, request_frame(&agent, &req));
    let (card, _) = next_card(&shared, before);
    // Someone who is not the owner cannot answer by reply.
    on_card(
        &shared,
        &agent,
        &card,
        "text",
        json!({"text": "do nothing"}),
        "org",
    );
    on_card(
        &shared,
        &agent,
        &card,
        "text",
        json!({"text": "use Redis"}),
        "owner",
    );
    let log = wait_for(30, || {
        let log = agent_log(&d);
        log.contains("revising: use Redis").then_some(log)
    });
    assert!(log.contains("plan: reject"), "{log}");
    assert!(!log.contains("do nothing"), "{log}");
    assert!(log.contains(": changes by @ada via room:#eng"), "{log}");
    // The revision finishes the request it belongs to.
    let done = wait_for(30, || {
        posts(&shared)
            .into_iter()
            .find(|p| p.contains("revising: use Redis"))
    });
    assert!(
        done.starts_with("Done: propose a cache\nrevising: use Redis"),
        "{done}"
    );
    assert!(!posts(&shared).iter().any(|p| p.starts_with("Stopped")));

    // A question becomes a poll; answered from the CLI first, the room
    // hears it, and a late vote is told who decided.
    turns_ended(&d, 2);
    let before = post_count(&shared);
    let req = request(&shared.lock().unwrap(), "ask about the database");
    push(&shared, request_frame(&agent, &req));
    let (card, body) = next_card(&shared, before);
    assert_eq!(body["body"]["block"], "poll");
    assert_eq!(
        body["body"]["question"],
        "Which database should we use? (or reply in your own words)"
    );
    assert_eq!(
        body["body"]["options"],
        json!([{"id": "1", "label": "Postgres (Recommended)"}, {"id": "2", "label": "SQLite"}])
    );
    let dec = c
        .call::<DecisionList>(&DecisionListParams::default())
        .unwrap()
        .remove(0);
    c.call::<cortadis_daemon_protocol::methods::DecisionAnswer>(
        &cortadis_daemon_protocol::decision::DecisionAnswerParams {
            id: dec.id.clone(),
            option: Some("2".into()),
            text: None,
            via: "cli".into(),
        },
    )
    .unwrap();
    wait_for(30, || {
        posts(&shared)
            .iter()
            .any(|p| p == "Decided via cli by owner: 2.")
            .then_some(())
    });
    on_card(
        &shared,
        &agent,
        &card,
        "action",
        json!({"action": "vote", "option_id": "1"}),
        "owner",
    );
    let late = format!("{} was already decided by owner via cli", dec.id);
    wait_for(30, || {
        posts(&shared).iter().any(|p| p == &late).then_some(())
    });
    let log = wait_for(30, || {
        let log = agent_log(&d);
        log.contains(r#"answer: accept {"question_0":"SQLite"}"#)
            .then_some(log)
    });
    assert!(!log.contains("Postgres (Recommended)\"}"), "{log}");

    // A question answered by a reply in the owner's words.
    turns_ended(&d, 3);
    let before = post_count(&shared);
    let req = request(&shared.lock().unwrap(), "ask about the database");
    push(&shared, request_frame(&agent, &req));
    let (card, _) = next_card(&shared, before);
    on_card(
        &shared,
        &agent,
        &card,
        "text",
        json!({"text": "DuckDB"}),
        "owner",
    );
    wait_for(30, || {
        agent_log(&d)
            .contains(r#"answer: accept {"question_0_custom":"DuckDB"}"#)
            .then_some(())
    });

    // A revised plan comes back to the room as a card of its own.
    turns_ended(&d, 4);
    let before = post_count(&shared);
    let req = request(&shared.lock().unwrap(), "propose-codex a cache");
    push(&shared, request_frame(&agent, &req));
    let (card, _) = next_card(&shared, before);
    let before = post_count(&shared);
    on_card(
        &shared,
        &agent,
        &card,
        "text",
        json!({"text": "again"}),
        "owner",
    );
    let (card, body) = next_card(&shared, before);
    assert_eq!(body["body"]["block"], "approval");
    on_card(
        &shared,
        &agent,
        &card,
        "action",
        json!({"action": "approve"}),
        "owner",
    );
    wait_for(30, || {
        posts(&shared)
            .iter()
            .any(|p| p.starts_with("Done: propose-codex a cache"))
            .then_some(())
    });

    // A vote picks an option; a question without free text takes a reply
    // that names one.
    let before = post_count(&shared);
    let req = request(&shared.lock().unwrap(), "ask-codex about deploying");
    push(&shared, request_frame(&agent, &req));
    let (card, _) = next_card(&shared, before);
    let before = post_count(&shared);
    on_card(
        &shared,
        &agent,
        &card,
        "action",
        json!({"action": "vote", "option_id": "2"}),
        "owner",
    );
    let (card, body) = next_card(&shared, before);
    assert_eq!(body["body"]["question"], "Which size?");
    on_card(
        &shared,
        &agent,
        &card,
        "text",
        json!({"text": "huge"}),
        "owner",
    );
    wait_for(30, || {
        posts(&shared)
            .iter()
            .any(|p| p.ends_with("takes one of its options: 1, 2."))
            .then_some(())
    });
    on_card(
        &shared,
        &agent,
        &card,
        "text",
        json!({"text": "large"}),
        "owner",
    );
    wait_for(30, || {
        agent_log(&d)
            .contains(r#"answer: accept {"env":"Prod","size":"Large"}"#)
            .then_some(())
    });
}

#[test]
fn unauthorized_signs_out_until_credentials_change() {
    let (shared, http_port, ws_port) = start_fake();
    let home = Home::new();
    let creds = home.0.join("cli");
    std::fs::create_dir_all(&creds).unwrap();
    std::fs::write(
        creds.join("credentials.toml"),
        format!("token = \"{PERSON}\"\nhandle = \"ada\"\n"),
    )
    .unwrap();
    home.write(
        "daemon.toml",
        &fake_config(&format!(
            "machine = \"ada-mbp\"\n[cortadis]\napi_url = \"http://127.0.0.1:{http_port}\"\nsocket_url = \"ws://127.0.0.1:{ws_port}/v1/socket\"\nreconnect_min_ms = 200\nreconnect_max_ms = 500\n"
        )),
    );
    let creds_s = creds.display().to_string();
    let d = TestDaemon::start_with(
        home,
        &[("CORTADIS_LINK", "on"), ("CORTADIS_CONFIG_DIR", &creds_s)],
    );
    wait_for(20, || {
        (shared.lock().unwrap().connections >= 1).then_some(())
    });
    let mut spec = AgentSpec::new("rev", "fake", d.project("rev"));
    spec.rooms = vec!["#eng".into()];
    d.client()
        .call::<AgentCreate>(&CreateParams {
            spec,
            move_here: false,
        })
        .unwrap();
    wait_for(20, || {
        (!frames(&shared, "subscribe").is_empty()).then_some(())
    });
    let st = d.client().call::<DaemonStatus>(&()).unwrap();
    assert_eq!(st.link.state, LinkState::Connected, "{st:?}");
    let account = st.account.as_ref().expect("signed in");
    assert_eq!(account.handle, "ada");
    assert_eq!(account.server, format!("127.0.0.1:{http_port}"));
    let json = serde_json::to_value(&st).unwrap();
    assert_eq!(json["account"]["handle"], "ada");
    assert_eq!(json["link"]["state"], "connected");

    {
        let mut f = shared.lock().unwrap();
        f.reject_auth = true;
        let _ = f.to_daemon.take().unwrap().send(Message::Close(None));
    }
    wait_for(20, || {
        let st = d.client().call::<DaemonStatus>(&()).ok()?;
        (st.link.state == LinkState::SignedOut).then_some(st)
    });
    let st = d.client().call::<DaemonStatus>(&()).unwrap();
    assert_eq!(
        st.link.reason,
        Some(cortadis_daemon_protocol::daemon::SignOutReason::Expired)
    );
    assert!(st.account.is_none());
    let tries = shared.lock().unwrap().ws_tries;
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert_eq!(
        shared.lock().unwrap().ws_tries,
        tries,
        "signed out: no more reconnect attempts"
    );
    assert_eq!(
        d.client().call::<DaemonStatus>(&()).unwrap().link.state,
        LinkState::SignedOut
    );

    let expired = "your sign-in expired";
    let e = d
        .client()
        .call::<AgentCreate>(&CreateParams {
            spec: AgentSpec::new("solo", "fake", d.project("solo")),
            move_here: false,
        })
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::NOT_SIGNED_IN), "{e}");
    assert!(e.to_string().contains(expired), "{e}");
    let e = d
        .client()
        .call::<AgentJoin>(&RoomParams {
            name: "rev".into(),
            room: "#ops".into(),
        })
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::NOT_SIGNED_IN), "{e}");
    assert!(e.to_string().contains(expired), "{e}");
    let e = d
        .client()
        .call::<AgentRun>(&RunParams {
            name: "rev".into(),
            spec: None,
            rm: false,
            queue: false,
            prompt: None,
            fresh: false,
        })
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::NOT_SIGNED_IN), "{e}");
    assert!(e.to_string().contains(expired), "{e}");

    shared.lock().unwrap().reject_auth = false;
    std::fs::write(
        creds.join("credentials.toml"),
        format!("token = \"{PERSON}\"\nhandle = \"ada\"\n# refreshed\n"),
    )
    .unwrap();
    wait_for(20, || {
        (d.client()
            .call::<DaemonStatus>(&())
            .ok()
            .is_some_and(|s| s.link.state == LinkState::Connected))
        .then_some(())
    });
    let st = d.client().call::<DaemonStatus>(&()).unwrap();
    assert_eq!(st.account.as_ref().unwrap().handle, "ada");
    d.client()
        .call::<AgentJoin>(&RoomParams {
            name: "rev".into(),
            room: "#ops".into(),
        })
        .unwrap();
}
