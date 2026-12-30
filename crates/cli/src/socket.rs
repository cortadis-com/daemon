//! A client for WebSocket protocol v1 (`crates/socket/src/session.rs`): JSON frames
//! tagged by `op`, authenticated once on upgrade with a bearer token.

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// How often to ping while waiting for frames. Proxies close a WebSocket that is idle
/// for long enough (Cloudflare after about 100 seconds), and the server answers each
/// ping with a pong, so a quiet room's connection stays open.
const PING_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

pub struct Socket {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    ping: tokio::time::Interval,
}

fn ping_timer() -> tokio::time::Interval {
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping
}

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    /// The server refused the token (401 or 403 on upgrade).
    #[error("the socket rejected this token (HTTP {status}): {body}")]
    Rejected { status: u16, body: String },
    #[error("connecting to the socket: {0}")]
    Other(#[from] tungstenite::Error),
}

pub async fn connect(url: &str, token: &str) -> Result<Socket, ConnectError> {
    let mut req = url.into_client_request()?;
    let bearer = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|e| tungstenite::Error::HttpFormat(e.into()))?;
    req.headers_mut().insert("authorization", bearer);
    match tokio_tungstenite::connect_async(req).await {
        Ok((ws, _)) => Ok(Socket {
            ws,
            ping: ping_timer(),
        }),
        Err(tungstenite::Error::Http(resp)) if matches!(resp.status().as_u16(), 401 | 403) => {
            let body = resp
                .body()
                .as_ref()
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            Err(ConnectError::Rejected {
                status: resp.status().as_u16(),
                body,
            })
        }
        Err(e) => Err(e.into()),
    }
}

impl Socket {
    pub async fn send(&mut self, frame: Value) -> anyhow::Result<()> {
        self.ws
            .send(Message::Text(frame.to_string().into()))
            .await?;
        Ok(())
    }

    pub async fn subscribe(&mut self, room: &str, after: Option<i64>) -> anyhow::Result<()> {
        let mut frame = json!({ "op": "subscribe", "room": room });
        if let Some(after) = after {
            frame["after"] = json!(after);
        }
        self.send(frame).await
    }

    /// Send a text message; the reply is a `sent` or `error` frame with this `client_id`.
    pub async fn send_text(&mut self, room: &str, text: &str) -> anyhow::Result<String> {
        let client_id = ulid::Ulid::new().to_string();
        self.send(json!({
            "op": "send",
            "room": room,
            "client_id": client_id,
            "type": "text",
            "body": { "text": text },
        }))
        .await?;
        Ok(client_id)
    }

    /// The next JSON frame, or `None` once the socket closed.
    pub async fn next(&mut self) -> Option<anyhow::Result<Value>> {
        loop {
            let frame = tokio::select! {
                frame = self.ws.next() => frame?,
                _ = self.ping.tick() => {
                    if let Err(e) = self.ws.send(Message::Ping(Vec::new().into())).await {
                        return Some(Err(e.into()));
                    }
                    continue;
                }
            };
            match frame {
                Ok(Message::Text(text)) => {
                    return Some(serde_json::from_str(text.as_str()).map_err(Into::into));
                }
                Ok(Message::Close(frame)) => {
                    if let Some(frame) = frame {
                        return Some(Err(anyhow::anyhow!(
                            "socket closed ({}): {}",
                            u16::from(frame.code),
                            frame.reason
                        )));
                    }
                    return None;
                }
                Ok(_) => continue,
                Err(e) => return Some(Err(e.into())),
            }
        }
    }
}
