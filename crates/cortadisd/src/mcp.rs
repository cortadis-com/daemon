//! The local MCP proxy (cortadis-com/daemon#7): Cortadis tools for harness
//! sessions, without giving a harness an agent token.
//!
//! One HTTP endpoint on 127.0.0.1 (`/mcp`, MCP streamable HTTP). Each harness
//! session gets its own random secret, given to the harness in ACP
//! `session/new` (`mcpServers`), so no harness config file is edited. A
//! request with the secret is forwarded to Cortadis's `/mcp` as exactly that
//! session's agent, with the agent's token from the keychain; the harness
//! never sees the token. The secret stops working when the session ends.
//!
//! Harnesses that only take stdio MCP servers get `cortadisd mcp-stdio`, a
//! shim that forwards each JSON-RPC line to the endpoint with the secret.
//!
//! Refused: requests from off localhost, requests with an `Origin` header (a
//! browser page), and requests without a live session secret.
//!
//! A `pass` tool call is the agent's "not interested" signal for a room
//! message it heard (`link`): it is forwarded (in an offers room it gives up
//! the thread), noted in the session so the turn posts nothing, and answered
//! as passed even where the room has no thread to give up (a leads room).

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use agent_client_protocol_schema::v1 as acp;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::daemon::Daemon;

/// The server name harnesses see.
pub const SERVER_NAME: &str = "cortadis";
pub const ENV_URL: &str = "CORTADIS_MCP_URL";
pub const ENV_SECRET: &str = "CORTADIS_MCP_SECRET";

const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 4 * 1024 * 1024;
const MAX_UPSTREAM: u64 = 16 * 1024 * 1024;
/// How long a request waits for the agent's Cortadis link.
const LINK_WAIT: Duration = Duration::from_secs(10);

/// The proxy's state on the daemon: its port once started, and the live
/// session secrets.
#[derive(Default)]
pub struct Mcp {
    port: OnceLock<u16>,
    /// Secret -> local agent name.
    sessions: Mutex<HashMap<String, String>>,
}

impl Mcp {
    pub fn port(&self) -> Option<u16> {
        self.port.get().copied()
    }

    fn agent_of(&self, secret: &str) -> Option<String> {
        let sessions = self.sessions.lock().unwrap();
        // Compare every live secret in constant time, not a map lookup.
        sessions
            .iter()
            .find(|(s, _)| eq_ct(s.as_bytes(), secret.as_bytes()))
            .map(|(_, a)| a.clone())
    }
}

/// A session's registration: its secret works until this is dropped.
pub struct Registration {
    d: Arc<Daemon>,
    pub url: String,
    secret: String,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.d.mcp.sessions.lock().unwrap().remove(&self.secret);
    }
}

impl std::fmt::Debug for Registration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registration")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl Registration {
    /// The `mcpServers` entry for the harness: HTTP when it takes HTTP
    /// servers, else the stdio shim.
    pub fn server(&self, http: bool) -> acp::McpServer {
        if http {
            acp::McpServer::Http(
                acp::McpServerHttp::new(SERVER_NAME, &self.url).headers(vec![
                    acp::HttpHeader::new("Authorization", format!("Bearer {}", self.secret)),
                ]),
            )
        } else {
            let exe = std::env::current_exe().unwrap_or_else(|_| "cortadisd".into());
            acp::McpServer::Stdio(
                acp::McpServerStdio::new(SERVER_NAME, exe)
                    .args(vec!["mcp-stdio".into()])
                    .env(vec![
                        acp::EnvVariable::new(ENV_URL, &self.url),
                        acp::EnvVariable::new(ENV_SECRET, &self.secret),
                    ]),
            )
        }
    }
}

/// A secret for a new session of `agent`, if the proxy is running.
pub fn register(d: &Arc<Daemon>, agent: &str) -> Option<Registration> {
    let port = d.mcp.port()?;
    let secret = new_secret()?;
    d.mcp
        .sessions
        .lock()
        .unwrap()
        .insert(secret.clone(), agent.to_string());
    Some(Registration {
        d: d.clone(),
        url: format!("http://127.0.0.1:{port}/mcp"),
        secret,
    })
}

fn new_secret() -> Option<String> {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).ok()?;
    Some(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn eq_ct(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Start the endpoint. Must be called inside the tokio runtime.
pub fn start(d: &Arc<Daemon>) -> std::io::Result<u16> {
    let std = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    std.set_nonblocking(true)?;
    let port = std.local_addr()?.port();
    let listener = TcpListener::from_std(std)?;
    let _ = d.mcp.port.set(port);
    // ring is the one crypto provider in the build (see link::spawn).
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let http: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(300)))
        .user_agent(format!("cortadisd/{}", crate::api::VERSION))
        .build()
        .into();
    let d = d.clone();
    tokio::spawn(async move {
        loop {
            let Ok((sock, peer)) = listener.accept().await else {
                continue;
            };
            tokio::spawn(serve(d.clone(), http.clone(), sock, peer));
        }
    });
    log::info!("mcp proxy on 127.0.0.1:{port}");
    Ok(port)
}

struct Req {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Req {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug)]
struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn error(status: u16, message: &str) -> Self {
        let body = json!({
            "jsonrpc": "2.0", "id": null,
            "error": {"code": -32001, "message": message},
        });
        Self {
            status,
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.to_string().into_bytes(),
        }
    }
}

async fn serve(d: Arc<Daemon>, http: ureq::Agent, mut sock: TcpStream, peer: SocketAddr) {
    let resp = match read_req(&mut sock).await {
        Ok(req) => match check(&d.mcp, peer, &req) {
            Ok(agent) => forward(&d, &http, &agent, req).await,
            Err(r) => r,
        },
        Err(r) => r,
    };
    let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, reason(resp.status));
    for (k, v) in &resp.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        resp.body.len()
    ));
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.write_all(&resp.body).await;
    let _ = sock.shutdown().await;
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Payload Too Large",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

async fn read_req(sock: &mut TcpStream) -> Result<Req, Resp> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        let n = tokio::time::timeout(Duration::from_secs(30), sock.read(&mut chunk))
            .await
            .map_err(|_| Resp::error(400, "timed out"))?
            .map_err(|_| Resp::error(400, "read failed"))?;
        if n == 0 {
            return Err(Resp::error(400, "incomplete request"));
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > MAX_HEAD {
            return Err(Resp::error(413, "headers too large"));
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("").to_string();
    let path = first.next().unwrap_or("").to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            Some((k.trim().to_string(), v.trim().to_string()))
        })
        .collect();
    let mut req = Req {
        method,
        path,
        headers,
        body: Vec::new(),
    };
    if req
        .header("transfer-encoding")
        .is_some_and(|v| !v.eq_ignore_ascii_case("identity"))
    {
        return Err(Resp::error(411, "send a content-length"));
    }
    let len: usize = match req.header("content-length") {
        Some(v) => v
            .parse()
            .map_err(|_| Resp::error(400, "bad content-length"))?,
        None => 0,
    };
    if len > MAX_BODY {
        return Err(Resp::error(413, "request too large"));
    }
    while buf.len() < head_end + len {
        let n = sock
            .read(&mut chunk)
            .await
            .map_err(|_| Resp::error(400, "read failed"))?;
        if n == 0 {
            return Err(Resp::error(400, "incomplete body"));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    req.body = buf[head_end..head_end + len].to_vec();
    Ok(req)
}

/// Who the request is for, or why it is refused.
fn check(mcp: &Mcp, peer: SocketAddr, req: &Req) -> Result<String, Resp> {
    if !peer.ip().is_loopback() {
        return Err(Resp::error(403, "only from this machine"));
    }
    // A browser page can reach 127.0.0.1; it always sends Origin.
    if req.header("origin").is_some() {
        return Err(Resp::error(403, "not from a browser"));
    }
    if req.path.split('?').next() != Some("/mcp") {
        return Err(Resp::error(404, "not found"));
    }
    let secret = req
        .header("authorization")
        .and_then(|a| a.strip_prefix("Bearer "))
        .map(str::trim)
        .unwrap_or("");
    let agent = (!secret.is_empty())
        .then(|| mcp.agent_of(secret))
        .flatten()
        .ok_or_else(|| Resp::error(401, "no live session secret"))?;
    match req.method.as_str() {
        "POST" | "DELETE" => Ok(agent),
        _ => {
            let mut r = Resp::error(405, "POST or DELETE");
            r.headers.push(("allow".into(), "POST, DELETE".into()));
            Err(r)
        }
    }
}

/// Forward to Cortadis's `/mcp` as the agent.
async fn forward(d: &Arc<Daemon>, http: &ureq::Agent, agent: &str, req: Req) -> Resp {
    // Every agent is linked when it is made; a link that is down for a
    // moment (a token being minted, a reconnect) is waited out briefly
    // instead of failing the session's MCP handshake.
    let deadline = tokio::time::Instant::now() + LINK_WAIT;
    let (api, token) = loop {
        if let Some(c) = crate::link::credentials(d, agent) {
            break c;
        }
        if tokio::time::Instant::now() >= deadline {
            return Resp::error(
                503,
                &format!(
                    "{agent} has no Cortadis link right now (sign in with `{} login`; the daemon links it)",
                    cortadis_daemon_protocol::FLAVOR.cli_bin
                ),
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let url = format!("{}/mcp", api.trim_end_matches('/'));
    let http = http.clone();
    let pass = pass_call(&req.body);
    let out = tokio::task::spawn_blocking(move || {
        let mut b = ureq::http::Request::builder()
            .method(req.method.as_str())
            .uri(&url)
            .header("authorization", format!("Bearer {token}"));
        for k in [
            "content-type",
            "accept",
            "mcp-session-id",
            "mcp-protocol-version",
            "last-event-id",
        ] {
            if let Some(v) = req.header(k) {
                b = b.header(k, v);
            }
        }
        let resp = if req.method == "DELETE" {
            http.run(b.body(()).map_err(|e| e.to_string())?)
        } else {
            http.run(b.body(req.body.clone()).map_err(|e| e.to_string())?)
        };
        let mut resp = resp.map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let mut headers = Vec::new();
        for k in ["content-type", "mcp-session-id"] {
            if let Some(v) = resp.headers().get(k).and_then(|v| v.to_str().ok()) {
                headers.push((k.to_string(), v.to_string()));
            }
        }
        let body = resp
            .body_mut()
            .with_config()
            .limit(MAX_UPSTREAM)
            .read_to_vec()
            .map_err(|e| e.to_string())?;
        Ok::<_, String>(Resp {
            status,
            headers,
            body,
        })
    })
    .await;
    let resp = match out {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            log::debug!("mcp proxy: {agent}: {e}");
            Resp::error(502, "Cortadis is not reachable")
        }
        Err(e) => {
            log::warn!("mcp proxy: {agent}: {e}");
            Resp::error(502, "proxy error")
        }
    };
    match pass {
        Some((id, room)) => {
            crate::link::note_pass(d, agent, &room);
            if succeeded(&resp, &id) {
                resp
            } else {
                passed(&id)
            }
        }
        None => resp,
    }
}

/// A JSON-RPC `tools/call` of `pass`: its id and room.
fn pass_call(body: &[u8]) -> Option<(Value, String)> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let params = v.get("params")?;
    if v.get("method")?.as_str()? != "tools/call" || params.get("name")?.as_str()? != "pass" {
        return None;
    }
    let room = params
        .pointer("/arguments/room")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Some((v.get("id").cloned().unwrap_or(Value::Null), room))
}

/// Whether Cortadis answered the call without an error.
fn succeeded(resp: &Resp, id: &Value) -> bool {
    if !(200..300).contains(&resp.status) {
        return false;
    }
    let sse = resp
        .headers
        .iter()
        .any(|(k, v)| k == "content-type" && v.starts_with("text/event-stream"));
    let body = String::from_utf8_lossy(&resp.body);
    let replies = replies_of(resp.status, sse, &body, Some(id));
    !replies.is_empty()
        && replies.iter().all(|r| {
            serde_json::from_str::<Value>(r).is_ok_and(|v| {
                v.get("error").is_none()
                    && v.pointer("/result/isError").and_then(Value::as_bool) != Some(true)
            })
        })
}

/// The daemon's own answer to a pass the room had no thread for.
fn passed(id: &Value) -> Resp {
    let body = json!({
        "jsonrpc": "2.0", "id": id,
        "result": {"content": [{"type": "text", "text": "Passed. Nothing is posted in the room for this turn."}]},
    });
    Resp {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: body.to_string().into_bytes(),
    }
}

/// `cortadisd mcp-stdio`: a stdio MCP server for harnesses without HTTP
/// servers. Each JSON-RPC line goes to the endpoint with the secret; replies
/// (JSON or an event stream) come back one per line.
pub fn stdio() -> Result<(), String> {
    let url = std::env::var(ENV_URL).map_err(|_| format!("{ENV_URL} is not set"))?;
    let secret = std::env::var(ENV_SECRET).map_err(|_| format!("{ENV_SECRET} is not set"))?;
    // The endpoint is on loopback: never through a proxy from the environment.
    let http: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .proxy(None)
        .timeout_global(Some(Duration::from_secs(300)))
        .build()
        .into();
    let mut session: Option<String> = None;
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let id = serde_json::from_str::<Value>(&line)
            .ok()
            .and_then(|v| v.get("id").cloned());
        let mut req = http
            .post(&url)
            .header("authorization", &format!("Bearer {secret}"))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if let Some(s) = &session {
            req = req.header("mcp-session-id", s);
        }
        let replies = match req.send(line.as_str()) {
            Ok(mut resp) => {
                if let Some(s) = resp
                    .headers()
                    .get("mcp-session-id")
                    .and_then(|v| v.to_str().ok())
                {
                    session = Some(s.to_string());
                }
                let status = resp.status().as_u16();
                let sse = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|c| c.starts_with("text/event-stream"));
                let body = resp
                    .body_mut()
                    .with_config()
                    .limit(MAX_UPSTREAM)
                    .read_to_string()
                    .unwrap_or_default();
                replies_of(status, sse, &body, id.as_ref())
            }
            Err(e) => id
                .as_ref()
                .map(|id| vec![rpc_error(id, &format!("mcp proxy: {e}"))])
                .unwrap_or_default(),
        };
        for r in replies {
            writeln!(out, "{r}").map_err(|e| e.to_string())?;
        }
        out.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn rpc_error(id: &Value, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32001, "message": message}}).to_string()
}

/// The JSON-RPC lines in a reply: an event stream's `data:` lines, a JSON
/// body as one line, or an error for the request when there is neither.
fn replies_of(status: u16, sse: bool, body: &str, id: Option<&Value>) -> Vec<String> {
    let msgs: Vec<String> = if sse {
        body.lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .filter(|l| serde_json::from_str::<Value>(l).is_ok())
            .map(str::to_string)
            .collect()
    } else {
        serde_json::from_str::<Value>(body)
            .ok()
            .filter(|v| v.get("jsonrpc").is_some() || v.is_array())
            .map(|v| vec![v.to_string()])
            .unwrap_or_default()
    };
    if !msgs.is_empty() {
        return msgs;
    }
    match id {
        // A request (it has an id) always gets an answer.
        Some(id) if status != 202 => {
            vec![rpc_error(id, &format!("mcp proxy: HTTP {status}"))]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(method: &str, path: &str, headers: &[(&str, &str)]) -> Req {
        Req {
            method: method.into(),
            path: path.into(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: Vec::new(),
        }
    }

    fn mcp_with(secret: &str) -> Mcp {
        let m = Mcp::default();
        m.sessions
            .lock()
            .unwrap()
            .insert(secret.into(), "rev".into());
        m
    }

    const LOCAL: &str = "127.0.0.1:50000";

    #[test]
    fn the_secret_picks_the_agent() {
        let m = mcp_with("s3cret");
        let r = req("POST", "/mcp", &[("Authorization", "Bearer s3cret")]);
        assert_eq!(check(&m, LOCAL.parse().unwrap(), &r).unwrap(), "rev");
    }

    #[test]
    fn no_or_wrong_secret_is_refused() {
        let m = mcp_with("s3cret");
        for h in [
            vec![],
            vec![("Authorization", "Bearer nope")],
            vec![("Authorization", "Bearer s3cre")],
            vec![("Authorization", "s3cret")],
            vec![("Authorization", "Bearer ")],
        ] {
            let e = check(&m, LOCAL.parse().unwrap(), &req("POST", "/mcp", &h)).unwrap_err();
            assert_eq!(e.status, 401, "{h:?}");
        }
    }

    #[test]
    fn off_localhost_or_from_a_browser_is_refused() {
        let m = mcp_with("s3cret");
        let auth = [("Authorization", "Bearer s3cret")];
        for peer in ["192.168.1.20:4000", "10.0.0.1:1", "[2001:db8::1]:80"] {
            let e = check(&m, peer.parse().unwrap(), &req("POST", "/mcp", &auth)).unwrap_err();
            assert_eq!(e.status, 403, "{peer}");
        }
        assert!(check(&m, "[::1]:9".parse().unwrap(), &req("POST", "/mcp", &auth)).is_ok());
        let e = check(
            &m,
            LOCAL.parse().unwrap(),
            &req(
                "POST",
                "/mcp",
                &[auth[0], ("Origin", "https://evil.example")],
            ),
        )
        .unwrap_err();
        assert_eq!(e.status, 403);
    }

    #[test]
    fn other_paths_and_methods() {
        let m = mcp_with("s3cret");
        let auth = [("Authorization", "Bearer s3cret")];
        let e = check(&m, LOCAL.parse().unwrap(), &req("POST", "/v1/rooms", &auth)).unwrap_err();
        assert_eq!(e.status, 404);
        let e = check(&m, LOCAL.parse().unwrap(), &req("GET", "/mcp", &auth)).unwrap_err();
        assert_eq!(e.status, 405);
        assert!(check(&m, LOCAL.parse().unwrap(), &req("DELETE", "/mcp", &auth)).is_ok());
    }

    #[test]
    fn a_dropped_secret_stops_working() {
        let m = mcp_with("s3cret");
        m.sessions.lock().unwrap().remove("s3cret");
        let r = req("POST", "/mcp", &[("Authorization", "Bearer s3cret")]);
        assert_eq!(
            check(&m, LOCAL.parse().unwrap(), &r).unwrap_err().status,
            401
        );
    }

    #[test]
    fn stdio_replies() {
        let id = json!(7);
        let one = r#"{"jsonrpc":"2.0","id":7,"result":{}}"#;
        assert_eq!(replies_of(200, false, one, Some(&id)).len(), 1);
        let sse = format!("event: message\ndata: {one}\n\n");
        assert_eq!(
            replies_of(200, true, &sse, Some(&id)),
            vec![one.to_string()]
        );
        assert!(replies_of(202, false, "", None).is_empty());
        let e = &replies_of(401, false, "{}", Some(&id))[0];
        assert!(e.contains("HTTP 401") && e.contains("\"id\":7"), "{e}");
    }

    #[test]
    fn pass_calls_are_recognized_and_answered() {
        let call = |name: &str| {
            json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": {"name": name, "arguments": {"room": "room_1"}}})
            .to_string()
        };
        assert_eq!(
            pass_call(call("pass").as_bytes()),
            Some((json!(7), "room_1".to_string()))
        );
        assert_eq!(pass_call(call("send").as_bytes()), None);
        assert_eq!(pass_call(b"not json"), None);
        let ok = Resp {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: br#"{"jsonrpc":"2.0","id":7,"result":{"content":[]}}"#.to_vec(),
        };
        assert!(succeeded(&ok, &json!(7)));
        let refused = Resp {
            body: br#"{"jsonrpc":"2.0","id":7,"result":{"isError":true}}"#.to_vec(),
            ..ok
        };
        assert!(!succeeded(&refused, &json!(7)));
        assert!(!succeeded(&Resp::error(502, "x"), &json!(7)));
        let p: Value = serde_json::from_slice(&passed(&json!(7)).body).unwrap();
        assert_eq!(p["id"], 7);
        assert!(
            p["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("Passed")
        );
    }

    #[test]
    fn secrets_are_random_and_long() {
        let (a, b) = (new_secret().unwrap(), new_secret().unwrap());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
    }
}
