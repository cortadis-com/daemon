//! Method dispatch for one connection.

use std::collections::HashMap;
use std::sync::Arc;

use cortadis_daemon_protocol::events::{
    Event, EventNotification, SubscribeParams, SubscribeResult, UnsubscribeParams,
};
use cortadis_daemon_protocol::handshake::{self, HelloParams, HelloResult};
use cortadis_daemon_protocol::methods::{self, Method};
use cortadis_daemon_protocol::rpc::{EVENT_NOTIFICATION, Notification, RpcError, codes};
use cortadis_daemon_protocol::{MIN_PROTOCOL_VERSION, PROTOCOL_VERSION, daemon as dtypes};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{broadcast, mpsc};

use crate::daemon::Daemon;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Per-connection state.
pub struct Conn {
    pub protocol: Option<u32>,
    pub subs: HashMap<u64, SubscribeParams>,
    pub events: Option<broadcast::Receiver<Event>>,
    pub out: mpsc::Sender<String>,
}

impl Conn {
    pub fn new(out: mpsc::Sender<String>) -> Self {
        Self {
            protocol: None,
            subs: HashMap::new(),
            events: None,
            out,
        }
    }

    /// Forward one daemon event to every matching subscription.
    pub async fn deliver(&self, event: &Event) {
        for (id, sub) in &self.subs {
            if !sub.topics.is_empty() && !sub.topics.contains(&event.topic()) {
                continue;
            }
            if let Some(a) = &sub.agent
                && event.agent() != Some(a.as_str())
            {
                continue;
            }
            let n = EventNotification {
                subscription: *id,
                event: event.clone(),
            };
            let msg = Notification::new(
                EVENT_NOTIFICATION,
                serde_json::to_value(n).unwrap_or_default(),
            );
            let _ = self
                .out
                .send(serde_json::to_string(&msg).unwrap_or_default())
                .await;
        }
    }
}

pub fn params<T: DeserializeOwned>(v: Value) -> Result<T, RpcError> {
    serde_json::from_value(v).map_err(|e| RpcError::new(codes::INVALID_PARAMS, e.to_string()))
}

pub fn ok<T: Serialize>(v: T) -> Result<Value, RpcError> {
    serde_json::to_value(v).map_err(|e| RpcError::new(codes::INTERNAL_ERROR, e.to_string()))
}

pub async fn dispatch(
    d: &Arc<Daemon>,
    conn: &mut Conn,
    method: &str,
    p: Value,
) -> Result<Value, RpcError> {
    if method == methods::Hello::NAME {
        return hello(conn, params(p)?);
    }
    let Some(protocol) = conn.protocol else {
        return Err(RpcError::new(
            codes::HANDSHAKE_REQUIRED,
            "send daemon.hello first",
        ));
    };
    match method {
        methods::DaemonVersion::NAME => ok(dtypes::DaemonVersion {
            version: VERSION.into(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
        }),
        methods::DaemonStatus::NAME => ok(status(d, protocol)),
        methods::Subscribe::NAME => {
            let sp: SubscribeParams = params(p)?;
            let id = d.next_id();
            if conn.events.is_none() {
                conn.events = Some(d.subscribe());
            }
            conn.subs.insert(id, sp);
            ok(SubscribeResult { subscription: id })
        }
        methods::Unsubscribe::NAME => {
            let up: UnsubscribeParams = params(p)?;
            if conn.subs.remove(&up.subscription).is_none() {
                return Err(RpcError::new(codes::NOT_FOUND, "no such subscription"));
            }
            if conn.subs.is_empty() {
                conn.events = None;
            }
            ok(())
        }
        _ => Err(RpcError::new(
            codes::METHOD_NOT_FOUND,
            format!("unknown method {method:?}"),
        )),
    }
}

fn hello(conn: &mut Conn, p: HelloParams) -> Result<Value, RpcError> {
    if conn.protocol.is_some() {
        return Err(RpcError::new(
            codes::ALREADY_HANDSHAKEN,
            "daemon.hello already sent on this connection",
        ));
    }
    match handshake::negotiate(
        p.min_protocol_version,
        p.protocol_version,
        MIN_PROTOCOL_VERSION,
        PROTOCOL_VERSION,
    ) {
        Ok(v) => {
            conn.protocol = Some(v);
            log::debug!("hello from {:?}, protocol {v}", p.client);
            ok(HelloResult {
                protocol_version: v,
                min_protocol_version: MIN_PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
                daemon_version: VERSION.into(),
                pid: std::process::id(),
            })
        }
        Err(m) => {
            log::warn!("refused client {:?}: {}", p.client, m.message());
            Err(RpcError::new(codes::VERSION_UNSUPPORTED, m.message())
                .with_data(serde_json::to_value(&m).unwrap_or_default()))
        }
    }
}

fn status(d: &Daemon, protocol: u32) -> dtypes::DaemonStatus {
    dtypes::DaemonStatus {
        pid: std::process::id(),
        version: VERSION.into(),
        protocol_version: protocol,
        started_at: d.started_unix(),
        uptime_secs: d.started_at.elapsed().map(|e| e.as_secs()).unwrap_or(0),
        socket: d.paths.socket.display().to_string(),
        config_dir: d.paths.root.display().to_string(),
        machine: d.machine.clone(),
        agents_total: 0,
        agents_running: 0,
        agents_queued: 0,
        max_running: 0,
        keychain: d.secrets.kind().into(),
    }
}

/// Release whatever the connection held.
pub async fn close(_d: &Arc<Daemon>, conn: &mut Conn) {
    conn.subs.clear();
    conn.events = None;
}
