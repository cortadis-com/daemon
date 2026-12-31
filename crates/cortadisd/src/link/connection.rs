//! The WebSocket to Cortadis: where to connect, the owner's sign-in,
//! hello/auth, heartbeat timing, reconnect backoff, and the HTTP client
//! the rest of the link uses for REST.

use std::time::Duration;

use cortadis_daemon_protocol::FLAVOR;
use futures_util::{SinkExt, StreamExt};
use rtp::machine::{self as wire, MachineClientFrame};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Message, http::HeaderValue};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::Link;
use super::util::str_of;
use crate::config::Config;

pub const DEFAULT_API: &str = FLAVOR.api_url;
/// The server's own floor for heartbeats.
const MIN_HEARTBEAT: Duration = Duration::from_secs(30);
/// How long `hello` may take.
const HELLO_TIMEOUT: Duration = Duration::from_secs(30);
/// A connection that lasted this long resets the backoff.
pub(super) const STABLE: Duration = Duration::from_secs(60);

pub(super) const NOT_SIGNED_IN: &str = "not signed in";

pub(super) type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Where the link connects, from `[cortadis]` in daemon.toml.
#[derive(Clone, Debug)]
pub struct Settings {
    pub api_url: String,
    pub socket_url: String,
    pub heartbeat: Duration,
    pub backoff_min: Duration,
    pub backoff_max: Duration,
}

impl Settings {
    /// None when the link is off (`enabled = false` or `CORTADIS_LINK=off`).
    pub fn from_config(c: &Config) -> Option<Self> {
        let env_off =
            cortadis_daemon_protocol::paths::env_str(cortadis_daemon_protocol::paths::ENV_LINK)
                .is_some_and(|v| v == "off" || v == "0");
        let enabled = cortadis_daemon_protocol::paths::pick(
            None,
            env_off.then_some(false),
            Some(c.cortadis.enabled),
            None,
            true,
        );
        if !enabled {
            return None;
        }
        let api_url = c
            .cortadis
            .api_url
            .clone()
            .unwrap_or_else(|| DEFAULT_API.into())
            .trim_end_matches('/')
            .to_string();
        let socket_url = c
            .cortadis
            .socket_url
            .clone()
            .unwrap_or_else(|| socket_for(&api_url));
        Some(Self {
            api_url,
            socket_url,
            heartbeat: Duration::from_secs(c.cortadis.heartbeat_secs).max(MIN_HEARTBEAT),
            backoff_min: Duration::from_millis(c.cortadis.reconnect_min_ms.max(100)),
            backoff_max: Duration::from_millis(c.cortadis.reconnect_max_ms.max(1000)),
        })
    }
}

/// The socket that goes with an API, by the CLI's rule.
pub fn socket_for(api: &str) -> String {
    match api {
        a if a == FLAVOR.api_url => FLAVOR.socket_url.into(),
        "https://api.cortadis.com" => "wss://ws.cortadis.com/v1/socket".into(),
        a if is_dev(a) => "ws://localhost:8091/v1/socket".into(),
        a => format!(
            "{}/v1/socket",
            a.replacen("https://", "wss://", 1)
                .replacen("http://", "ws://", 1)
        ),
    }
}

pub(super) fn host_of(url: &str) -> &str {
    url.split("://")
        .nth(1)
        .unwrap_or(url)
        .split(['/', '?'])
        .next()
        .unwrap_or_default()
}

/// A server on this machine, as the CLI decides it.
pub fn is_dev(api: &str) -> bool {
    let host = host_of(api);
    let host = match host.rsplit_once(':') {
        Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => host,
    };
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

/// The owner's session token from the CLI's credentials file for this server.
/// Read on every connect, so signing in later is picked up; never stored.
pub fn person_token(api: &str) -> Option<String> {
    super::account::sign_in(api).map(|s| s.token)
}

pub(super) async fn next_ws(ws: &mut Option<Ws>) -> Option<Result<Message, String>> {
    match ws {
        Some(w) => w.next().await.map(|r| r.map_err(|e| e.to_string())),
        None => std::future::pending().await,
    }
}

/// Full jitter: a random wait in [0, min(max, min * 2^attempt)].
pub fn backoff(min: Duration, max: Duration, attempt: u32) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let cap = min
        .saturating_mul(1u32 << attempt.min(20))
        .min(max)
        .as_millis() as u64;
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u32(attempt);
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    Duration::from_millis(h.finish() % (cap + 1))
}

impl Link {
    pub(super) fn api_url(&self) -> &str {
        &self.s.api_url
    }

    pub(super) async fn http(
        &self,
        method: &'static str,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> Result<Value, String> {
        let url = format!("{}/v1{path}", self.s.api_url);
        let agent = self.http.clone();
        let auth = format!("Bearer {token}");
        tokio::task::spawn_blocking(move || {
            let resp = match (method, body) {
                ("GET", _) => agent.get(&url).header("authorization", &auth).call(),
                (m, b) => {
                    let b = b.unwrap_or(json!({})).to_string();
                    let req = match m {
                        "PATCH" => agent.patch(&url),
                        "PUT" => agent.put(&url),
                        _ => agent.post(&url),
                    };
                    req.header("authorization", &auth)
                        .header("content-type", "application/json")
                        .send(b)
                }
            };
            let mut resp = resp.map_err(|e| format!("{method} {url}: {e}"))?;
            let status = resp.status().as_u16();
            let text = resp.body_mut().read_to_string().unwrap_or_default();
            let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if (200..300).contains(&status) {
                Ok(v)
            } else {
                let code = v
                    .pointer("/error/code")
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                let msg = v
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Err(format!("{method} {url}: HTTP {status} {code} {msg}"))
            }
        })
        .await
        .map_err(|e| e.to_string())?
        .inspect_err(|e| {
            if crate::link::account::is_unauthorized(e) {
                let token = crate::link::account::sign_in(&self.s.api_url).map(|s| s.token);
                self.d.account.set_signed_out(
                    &self.d,
                    Some(crate::link::account::sign_out_reason(e)),
                    e.clone(),
                    token,
                );
            }
        })
    }

    pub(super) async fn send(&self, ws: &mut Option<Ws>, frame: Value) {
        if let Some(w) = ws
            && let Err(e) = w.send(Message::Text(frame.to_string().into())).await
        {
            log::debug!("cortadis link: send failed: {e}");
        }
    }

    pub(super) async fn send_as(&self, ws: &mut Option<Ws>, agent: &str, frame: Value) {
        match agent.parse::<rtp::AgentId>() {
            Ok(id) => self.send(ws, wire::scope(frame, &id)).await,
            Err(_) => log::warn!("cortadis link: bad agent id {agent}"),
        }
    }

    pub(super) async fn connect(&mut self) -> Result<Ws, String> {
        let person = person_token(&self.s.api_url).ok_or_else(|| {
            format!(
                "{NOT_SIGNED_IN}: run `{} login` for this server",
                FLAVOR.cli_bin
            )
        })?;
        let mut req = self
            .s
            .socket_url
            .as_str()
            .into_client_request()
            .map_err(|e| format!("socket url: {e}"))?;
        req.headers_mut().insert(
            "authorization",
            HeaderValue::from_str(&format!("Bearer {person}")).map_err(|e| e.to_string())?,
        );
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.map_err(|e| {
            if let tokio_tungstenite::tungstenite::Error::Http(resp) = &e
                && resp.status().as_u16() == 401
            {
                let body = resp
                    .body()
                    .as_ref()
                    .map(|b| String::from_utf8_lossy(b).into_owned())
                    .unwrap_or_default();
                return format!(
                    "connecting to {}: HTTP 401 Unauthorized {body}",
                    self.s.socket_url
                );
            }
            format!("connecting to {}: {e}", self.s.socket_url)
        })?;
        let hello = MachineClientFrame::Hello(wire::Hello {
            machine: wire::MachineInfo {
                name: self.machine_name.clone(),
                os: Some(format!(
                    "{}-{}",
                    std::env::consts::OS,
                    std::env::consts::ARCH
                )),
                daemon_version: Some(crate::api::VERSION.into()),
            },
        });
        let hello = serde_json::to_string(&hello).map_err(|e| e.to_string())?;
        ws.send(Message::Text(hello.into()))
            .await
            .map_err(|e| e.to_string())?;
        let deadline = Instant::now() + HELLO_TIMEOUT;
        loop {
            let msg = tokio::time::timeout_at(deadline, ws.next())
                .await
                .map_err(|_| "no answer to hello".to_string())?;
            let Some(Ok(Message::Text(t))) = msg else {
                match msg {
                    Some(Ok(Message::Close(_))) | None => return Err("closed during hello".into()),
                    Some(Err(e)) => return Err(e.to_string()),
                    _ => continue,
                }
            };
            let v: Value = serde_json::from_str(t.as_str()).unwrap_or(Value::Null);
            match str_of(&v, "op") {
                "machine" => {
                    let id = str_of(&v, "id").to_string();
                    log::info!(
                        "cortadis link: connected as machine {} ({id})",
                        self.machine_name
                    );
                    self.set_machine(id);
                    return Ok(ws);
                }
                "error" => return Err(format!("hello refused: {}", str_of(&v, "message"))),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn sockets_follow_the_api() {
        assert_eq!(socket_for(DEFAULT_API), FLAVOR.socket_url);
        assert_eq!(
            socket_for("https://api.cortadis.com"),
            "wss://ws.cortadis.com/v1/socket"
        );
        assert_eq!(
            socket_for("http://localhost:8090"),
            "ws://localhost:8091/v1/socket"
        );
        assert_eq!(socket_for("https://x.example"), "wss://x.example/v1/socket");
        assert!(is_dev("http://127.0.0.1:9"));
        assert!(!is_dev("https://api.cortadis.com"));
    }

    #[test]
    fn backoff_stays_under_its_cap() {
        let (min, max) = (Duration::from_secs(1), Duration::from_secs(300));
        for attempt in 0..40 {
            let cap = min.saturating_mul(1 << attempt.min(20)).min(max);
            assert!(backoff(min, max, attempt) <= cap);
        }
    }
}
