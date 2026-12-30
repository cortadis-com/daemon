//! A small ACP (Agent Client Protocol) client peer: JSON-RPC 2.0, one
//! message per line, over a harness's stdin and stdout.
//!
//! Payload types come from `agent-client-protocol-schema`; this file only
//! does framing and request tracking on tokio, so the daemon keeps one
//! runtime and no extra async stack.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

/// ACP method names (the schema crate keeps its own private).
pub mod method {
    pub const INITIALIZE: &str = "initialize";
    pub const AUTH_STATUS: &str = "auth/status";
    pub const SESSION_NEW: &str = "session/new";
    pub const SESSION_LOAD: &str = "session/load";
    pub const SESSION_RESUME: &str = "session/resume";
    pub const SESSION_PROMPT: &str = "session/prompt";
    pub const SESSION_SET_MODE: &str = "session/set_mode";
    pub const SESSION_SET_CONFIG_OPTION: &str = "session/set_config_option";
    pub const SESSION_CANCEL: &str = "session/cancel";
    pub const SESSION_UPDATE: &str = "session/update";
    pub const REQUEST_PERMISSION: &str = "session/request_permission";
    pub const ELICITATION_CREATE: &str = "elicitation/create";
    pub const CANCEL_REQUEST: &str = "$/cancel_request";
}

/// Largest line accepted from a harness.
const MAX_LINE: usize = 16 * 1024 * 1024;

/// A JSON-RPC error from the harness, or a local failure (code 0).
#[derive(Debug, Clone)]
pub struct AcpError {
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for AcpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.code == 0 {
            f.write_str(&self.message)
        } else {
            write!(f, "{} (ACP error {})", self.message, self.code)
        }
    }
}

impl AcpError {
    pub fn local(m: impl Into<String>) -> Self {
        Self {
            code: 0,
            message: m.into(),
        }
    }
}

pub type Reply = Result<Value, AcpError>;

/// Something the harness sent that is not a reply to us.
#[derive(Debug)]
pub enum Incoming {
    Notification {
        method: String,
        params: Value,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// A line that is not JSON-RPC (some shims print to stdout).
    Noise(String),
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Reply>>>>;

pub struct Peer {
    out: mpsc::UnboundedSender<String>,
    pending: PendingMap,
    next: AtomicU64,
}

impl Peer {
    /// Start reader and writer tasks on the harness's pipes.
    pub fn start<W, R>(stdin: W, stdout: R) -> (Arc<Peer>, mpsc::Receiver<Incoming>)
    where
        W: AsyncWrite + Unpin + Send + 'static,
        R: AsyncRead + Unpin + Send + 'static,
    {
        let (out, mut out_rx) = mpsc::unbounded_channel::<String>();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (in_tx, in_rx) = mpsc::channel(256);
        tokio::spawn(async move {
            let mut w = stdin;
            while let Some(mut line) = out_rx.recv().await {
                line.push('\n');
                if w.write_all(line.as_bytes()).await.is_err() || w.flush().await.is_err() {
                    break;
                }
            }
        });
        tokio::spawn(read_loop(stdout, pending.clone(), in_tx));
        (
            Arc::new(Peer {
                out,
                pending,
                next: AtomicU64::new(1),
            }),
            in_rx,
        )
    }

    fn send(&self, v: Value) {
        let _ = self.out.send(v.to_string());
    }

    /// Send a request; the receiver gets the reply (or an error if the harness goes away).
    pub fn request<P: Serialize>(&self, method: &str, params: &P) -> oneshot::Receiver<Reply> {
        self.request_with_id(method, params).1
    }

    /// `request`, also returning the request id (for `$/cancel_request`).
    pub fn request_with_id<P: Serialize>(
        &self,
        method: &str,
        params: &P,
    ) -> (u64, oneshot::Receiver<Reply>) {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let params = match serde_json::to_value(params) {
            Ok(p) => p,
            Err(e) => {
                let _ = tx.send(Err(AcpError::local(e.to_string())));
                return (id, rx);
            }
        };
        lock(&self.pending).insert(id, tx);
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        (id, rx)
    }

    /// Request and wait, with a timeout, decoding the result.
    pub async fn call<P: Serialize, T: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
        timeout: Duration,
    ) -> Result<T, AcpError> {
        let rx = self.request(method, params);
        let v = match tokio::time::timeout(timeout, rx).await {
            Ok(r) => wait(r)?,
            Err(_) => {
                return Err(AcpError::local(format!(
                    "{method}: no answer in {timeout:?}"
                )));
            }
        };
        decode(method, v)
    }

    pub fn notify<P: Serialize>(&self, method: &str, params: &P) {
        let params = serde_json::to_value(params).unwrap_or(Value::Null);
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    pub fn respond(&self, id: Value, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    pub fn respond_error(&self, id: Value, code: i64, message: &str) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}));
    }
}

/// Turn a received reply into a value.
pub fn wait(r: Result<Reply, oneshot::error::RecvError>) -> Reply {
    r.unwrap_or_else(|_| Err(AcpError::local("the harness closed the connection")))
}

pub fn decode<T: DeserializeOwned>(method: &str, v: Value) -> Result<T, AcpError> {
    serde_json::from_value(v).map_err(|e| AcpError::local(format!("{method}: bad reply: {e}")))
}

fn lock(m: &PendingMap) -> std::sync::MutexGuard<'_, HashMap<u64, oneshot::Sender<Reply>>> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

async fn read_loop<R: AsyncRead + Unpin>(r: R, pending: PendingMap, tx: mpsc::Sender<Incoming>) {
    let mut reader = BufReader::new(r);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let mut limited = (&mut reader).take(MAX_LINE as u64 + 1);
        match limited.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) if buf.len() > MAX_LINE => {
                log::warn!("harness sent a line over {MAX_LINE} bytes; closing");
                break;
            }
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&buf);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let msg = match classify(text) {
            Some(Classified::Reply(id, reply)) => {
                match lock(&pending).remove(&id) {
                    Some(t) => {
                        let _ = t.send(reply);
                    }
                    None => log::debug!("reply for unknown request {id}"),
                }
                continue;
            }
            Some(Classified::Incoming(m)) => m,
            None => Incoming::Noise(text.to_string()),
        };
        if tx.send(msg).await.is_err() {
            break;
        }
    }
    // Fail whatever is still waiting.
    for (_, t) in lock(&pending).drain() {
        let _ = t.send(Err(AcpError::local("the harness closed the connection")));
    }
}

enum Classified {
    Reply(u64, Reply),
    Incoming(Incoming),
}

fn classify(text: &str) -> Option<Classified> {
    let v: Value = serde_json::from_str(text).ok()?;
    let obj = v.as_object()?;
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return None;
    }
    let params = obj.get("params").cloned().unwrap_or(Value::Null);
    match (obj.get("method").and_then(Value::as_str), obj.get("id")) {
        (Some(m), Some(id)) if !id.is_null() => Some(Classified::Incoming(Incoming::Request {
            id: id.clone(),
            method: m.to_string(),
            params,
        })),
        (Some(m), _) => Some(Classified::Incoming(Incoming::Notification {
            method: m.to_string(),
            params,
        })),
        (None, Some(id)) => {
            let id = id.as_u64()?;
            let reply = match obj.get("error") {
                Some(e) => Err(AcpError {
                    code: e.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                    message: e
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("error")
                        .to_string(),
                }),
                None => Ok(obj.get("result").cloned().unwrap_or(Value::Null)),
            };
            Some(Classified::Reply(id, reply))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn request_reply_and_incoming() {
        let (client_w, mut agent_r) = tokio::io::duplex(4096);
        let (mut agent_w, client_r) = tokio::io::duplex(4096);
        let (peer, mut incoming) = Peer::start(client_w, client_r);

        let rx = peer.request("initialize", &json!({"protocolVersion": 1}));
        let mut line = String::new();
        let mut r = BufReader::new(&mut agent_r);
        r.read_line(&mut line).await.unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["method"], "initialize");
        assert_eq!(v["params"]["protocolVersion"], 1);
        let id = v["id"].as_u64().unwrap();

        agent_w
            .write_all(
                format!(
                    "not json\n{{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{{\"a\":1}}}}\n{{\"jsonrpc\":\"2.0\",\"id\":\"p1\",\"method\":\"session/request_permission\",\"params\":{{}}}}\n{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"ok\":true}}}}\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        assert_eq!(wait(rx.await).unwrap()["ok"], true);
        assert!(matches!(incoming.recv().await, Some(Incoming::Noise(n)) if n == "not json"));
        assert!(
            matches!(incoming.recv().await, Some(Incoming::Notification { method, .. }) if method == "session/update")
        );
        assert!(matches!(incoming.recv().await, Some(Incoming::Request { id, .. }) if id == "p1"));

        // An error reply, then EOF fails the rest.
        let rx = peer.request("session/new", &json!({}));
        line.clear();
        r.read_line(&mut line).await.unwrap();
        let id = serde_json::from_str::<Value>(&line).unwrap()["id"]
            .as_u64()
            .unwrap();
        agent_w
            .write_all(format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32002,\"message\":\"nope\"}}}}\n").as_bytes())
            .await
            .unwrap();
        let e = wait(rx.await).unwrap_err();
        assert_eq!((e.code, e.message.as_str()), (-32002, "nope"));
        let rx = peer.request("session/prompt", &json!({}));
        drop(agent_w);
        assert!(wait(rx.await).is_err());
    }
}
