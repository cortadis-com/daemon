//! In-process fake Cortadis: the machine socket (`rtp::machine`) and the
//! REST the daemon and a person use. Room posts are stored and delivered
//! on the socket the way a real server does, including mentions and cards.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt, StreamExt};
use rtp::machine::{self as wire, MachineServerFrame};
use rtp::{AgentId, MachineId, MessageId, PersonId, RequestId, RoomId};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

use super::wait_for;

pub const PERSON: &str = "person-tok";
pub const AGENT_TOKEN: &str = "agent-secret-1";

#[derive(Default)]
pub struct Fake {
    pub room: String,
    pub person_id: String,
    pub agent: Option<(String, String)>,
    /// Requests sent on every attach (a real server drops delivered ones; the
    /// fake does not, so the daemon's own dedupe is tested too).
    pub queued: Vec<Value>,
    /// (method, path, body).
    pub http: Vec<(String, String, Value)>,
    /// (path, the TCP connection it came on), per HTTP request.
    pub http_conns: Vec<(String, u64)>,
    /// Frames from the daemon.
    pub frames: Vec<Value>,
    pub connections: u32,
    /// WebSocket handshakes, including those refused with 401.
    pub ws_tries: u32,
    pub seq: i64,
    /// The last decision card's message id, as the fake handed it out.
    pub card: Option<String>,
    pub to_daemon: Option<mpsc::UnboundedSender<Message>>,
    /// Another room of the owner's (`#ops`).
    pub ops: String,
    /// Rooms the agent is a member of.
    pub members: Vec<String>,
    /// The machine the agent is bound to.
    pub bound: Option<String>,
    /// The agent was retired (deleted).
    pub retired: bool,
    /// Creating an agent fails with a server error.
    pub fail_create: bool,
    /// The agent is the only agent in its rooms (otherwise `@zed/bot` is
    /// there too).
    pub alone: bool,
    /// Message IDs the fake handed out for posts, in order.
    pub posted: Vec<String>,
    /// Room messages, oldest first, as GET /rooms/{id}/messages returns them.
    pub messages: Vec<Value>,
    /// (sender handle, words) replayed in #ops before its `subscribed`.
    /// Joining #ops may resubscribe #eng first, which must not take it.
    pub history: Vec<(String, String)>,
    /// Person token is refused with 401 (expired or revoked sign-in).
    pub reject_auth: bool,
    /// 401 bodies say the token was revoked.
    pub revoked: bool,
}

impl Fake {
    fn room_name(&self, id: &str) -> &'static str {
        if id == self.ops { "ops" } else { "eng" }
    }

    fn room_id<'a>(&'a self, room: &'a str) -> &'a str {
        if room == "eng" || room == "#eng" {
            &self.room
        } else if room == "ops" || room == "#ops" {
            &self.ops
        } else {
            room
        }
    }

    /// The agent's rooms as the socket's `inbox` frame lists them.
    pub fn inbox(&self) -> Option<Value> {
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

    pub fn tell(&self, frame: Value) {
        if let Some(tx) = &self.to_daemon {
            let _ = tx.send(Message::Text(frame.to_string().into()));
        }
    }

    fn mentions_in(&self, text: &str, given: &[Value]) -> Vec<String> {
        let mut out: Vec<String> = given
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        if let Some((id, handle)) = &self.agent {
            let bare = handle.trim_start_matches('@');
            if (text.contains(handle) || text.contains(bare)) && !out.iter().any(|m| m == id) {
                out.push(id.clone());
            }
        }
        out
    }

    fn deliver(&self, message: Value, origin: &str) {
        let Some((agent, _)) = &self.agent else {
            return;
        };
        let Ok(id) = agent.parse::<AgentId>() else {
            return;
        };
        let mut ev = wire::scope(json!({"op": "event", "message": message}), &id);
        ev[wire::ORIGIN_KEY] = json!(origin);
        self.tell(ev);
    }
}

pub type Shared = Arc<Mutex<Fake>>;

pub fn request(f: &Fake, title: &str) -> Value {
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

pub fn request_frame(agent: &str, req: &Value) -> Value {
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

fn text_of(body: &Value) -> String {
    body.pointer("/body/text")
        .and_then(Value::as_str)
        .or_else(|| body.get("text").and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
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
    let path_only = path.split('?').next().unwrap_or(path);
    if method == "POST" && (path_only == "/auth/dev" || path_only == "/v1/auth/dev") {
        let handle = body["handle"].as_str().unwrap_or("ada");
        return (200, json!({"token": PERSON, "person": {"handle": handle}}));
    }
    let parts: Vec<&str> = path_only.trim_start_matches("/v1/").split('/').collect();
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
            let room = f.room_id(room).to_string();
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
            let room = f.room_id(room).to_string();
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
        ("GET", ["rooms", room, "messages"]) if person || agent => {
            let room = f.room_id(room).to_string();
            let messages: Vec<Value> = f
                .messages
                .iter()
                .filter(|m| m["room"] == room)
                .cloned()
                .collect();
            (200, json!({"messages": messages}))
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
        ("POST", ["rooms", room, "messages"]) if agent || person => {
            post_message(&mut f, room, agent, body)
        }
        _ => (
            401,
            json!({"error": {"code": "unauthenticated", "message": auth}}),
        ),
    }
}

fn post_message(f: &mut Fake, room: &str, as_agent: bool, body: Value) -> (u16, Value) {
    let room = f.room_id(room).to_string();
    f.seq += 1;
    let id = MessageId::new().to_string();
    f.posted.push(id.clone());
    if body["client_id"]
        .as_str()
        .is_some_and(|c| c.starts_with("decision:"))
    {
        f.card = Some(id.clone());
    }
    let kind = body["type"].as_str().unwrap_or("text").to_string();
    let words = text_of(&body);
    let given = body
        .get("mentions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mentions = if as_agent {
        Vec::new()
    } else {
        f.mentions_in(&words, &given)
    };
    let (from, handle, origin) = if as_agent {
        let (aid, h) = f.agent.clone().unwrap_or_default();
        (aid, h, "owner")
    } else {
        (f.person_id.clone(), "@ada".into(), "owner")
    };
    let mut msg = json!({
        "v": 1, "id": id, "room": room,
        "from": from, "from_handle": handle,
        "type": kind, "trust": "connected", "mentions": mentions,
        "seq": f.seq, "at": "2026-12-28T09:01:00Z",
        "summary": if words.is_empty() { body["summary"].as_str().unwrap_or("") } else { words.as_str() },
        "body": body.get("body").cloned().unwrap_or(body.clone()),
    });
    if let Some(c) = body.get("client_id") {
        msg["client_id"] = c.clone();
    }
    if let Some(c) = body.get("correlation_id") {
        msg["correlation_id"] = c.clone();
    }
    f.messages.push(msg.clone());
    // A real server delivers every message from someone else. Own posts
    // stay off the socket here so existing tests that inject frames stay
    // in control of what the daemon hears.
    if !as_agent {
        f.deliver(msg, origin);
    }
    (202, json!({"id": id}))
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

pub fn start_fake() -> (Shared, u16, u16) {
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

pub fn push(shared: &Shared, frame: Value) {
    let f = shared.lock().unwrap();
    f.to_daemon
        .as_ref()
        .expect("connected")
        .send(Message::Text(frame.to_string().into()))
        .unwrap();
}

pub fn calls(shared: &Shared, method: &str, path: &str) -> Vec<Value> {
    shared
        .lock()
        .unwrap()
        .http
        .iter()
        .filter(|(m, p, _)| m == method && p == path)
        .map(|(_, _, b)| b.clone())
        .collect()
}

pub fn frames(shared: &Shared, op: &str) -> Vec<Value> {
    shared
        .lock()
        .unwrap()
        .frames
        .iter()
        .filter(|f| f["op"] == op)
        .cloned()
        .collect()
}

pub fn statuses(shared: &Shared, req: &str) -> Vec<String> {
    calls(shared, "POST", &format!("/v1/requests/{req}"))
        .iter()
        .map(|b| b["status"].as_str().unwrap_or("").to_string())
        .collect()
}

/// A text message in #eng, pushed to the agent's socket. `from` None is a
/// new person; `origin` is how the server sees the sender. The real server's
/// machine socket sends it on every message from someone else, mentions or not.
pub fn say(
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

pub fn posts(shared: &Shared) -> Vec<String> {
    let room = shared.lock().unwrap().room.clone();
    calls(shared, "POST", &format!("/v1/rooms/{room}/messages"))
        .iter()
        .map(|b| b["body"]["text"].as_str().unwrap_or("").to_string())
        .collect()
}

/// Wait for post number `n` (0-based) in #eng.
pub fn post_no(shared: &Shared, n: usize) -> String {
    wait_for(30, || posts(shared).get(n).cloned())
}

/// A person's message in #eng answering `card`: an action or a reply.
pub fn on_card(shared: &Shared, agent: &str, card: &str, kind: &str, body: Value, origin: &str) {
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
pub fn next_card(shared: &Shared, before: usize) -> (String, Value) {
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

pub fn post_count(shared: &Shared) -> usize {
    posts(shared).len()
}

/// One HTTP call to the fake (or a real) API. Returns status and JSON.
pub fn http_json(
    base: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> (u16, Value) {
    let url = format!("{}{path}", base.trim_end_matches('/'));
    let host_path = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .unwrap_or(&url);
    let (host, _) = host_path.split_once('/').unwrap_or((host_path, ""));
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    let payload = body.map(|b| b.to_string()).unwrap_or_default();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n",
        payload.len()
    );
    if let Some(t) = token {
        req.push_str(&format!("authorization: Bearer {t}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(&payload);
    let mut sock = TcpStream::connect(host).expect("connect api");
    sock.write_all(req.as_bytes()).unwrap();
    let mut buf = Vec::new();
    sock.read_to_end(&mut buf).unwrap();
    let text = String::from_utf8_lossy(&buf);
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let json = text
        .split("\r\n\r\n")
        .nth(1)
        .and_then(|b| serde_json::from_str(b).ok())
        .unwrap_or(Value::Null);
    (status, json)
}

/// Person posts a room message on the fake HTTP API; the fake delivers it
/// on the machine socket.
pub fn post_as_person(http_port: u16, room: &str, body: Value) -> String {
    let (status, reply) = http_json(
        &format!("http://127.0.0.1:{http_port}"),
        "POST",
        &format!("/v1/rooms/{room}/messages"),
        Some(PERSON),
        Some(&body),
    );
    assert_eq!(status, 202, "{reply}");
    reply["id"].as_str().unwrap_or("").to_string()
}

pub fn room_messages(http_port: u16, room: &str) -> Vec<Value> {
    let (_, reply) = http_json(
        &format!("http://127.0.0.1:{http_port}"),
        "GET",
        &format!("/v1/rooms/{room}/messages?limit=200"),
        Some(PERSON),
        None,
    );
    reply["messages"].as_array().cloned().unwrap_or_default()
}
