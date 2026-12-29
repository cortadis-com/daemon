//! JSON-RPC 2.0 envelopes and error codes.
//!
//! Framing: each message is one JSON object on its own line (`\n`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const JSONRPC: &str = "2.0";

/// Notification method carrying an [`crate::events::EventNotification`].
pub const EVENT_NOTIFICATION: &str = "event";

/// Largest line the daemon accepts, in bytes.
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
#[serde(untagged)]
pub enum Id {
    Num(i64),
    Str(String),
}

/// A request (with `id`) or a notification (without).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Request {
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Id>,
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

impl Request {
    pub fn new(id: Id, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC.into(),
            id: Some(id),
            method: method.into(),
            params,
        }
    }
}

/// A message with a method and no id, sent by the daemon (events, exec output).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Notification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

impl Notification {
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC.into(),
            method: method.into(),
            params,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Response {
    pub jsonrpc: String,
    pub id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: Option<Id>, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC.into(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Option<Id>, error: RpcError) -> Self {
        Self {
            jsonrpc: JSONRPC.into(),
            id,
            result: None,
            error: Some(error),
        }
    }

    pub fn into_result(self) -> Result<Value, RpcError> {
        match self.error {
            Some(e) => Err(e),
            None => Ok(self.result.unwrap_or(Value::Null)),
        }
    }
}

/// Anything a client can read from the daemon.
#[derive(Clone, Debug)]
pub enum Incoming {
    Response(Response),
    Notification(Notification),
}

impl Incoming {
    pub fn parse(line: &str) -> Result<Self, serde_json::Error> {
        let v: Value = serde_json::from_str(line)?;
        if v.get("method").is_some() {
            Ok(Incoming::Notification(serde_json::from_value(v)?))
        } else {
            Ok(Incoming::Response(serde_json::from_value(v)?))
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

/// Error codes. Standard JSON-RPC codes plus daemon codes in -32000..-32099.
pub mod codes {
    pub const PARSE_ERROR: i32 = -32700;
    pub const INVALID_REQUEST: i32 = -32600;
    pub const METHOD_NOT_FOUND: i32 = -32601;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const INTERNAL_ERROR: i32 = -32603;

    /// A method was called before `daemon.hello`.
    pub const HANDSHAKE_REQUIRED: i32 = -32000;
    /// No protocol version both sides speak. `data` is a `VersionMismatch`.
    pub const VERSION_UNSUPPORTED: i32 = -32001;
    /// `daemon.hello` sent twice on one connection.
    pub const ALREADY_HANDSHAKEN: i32 = -32002;
    pub const NOT_FOUND: i32 = -32010;
    pub const ALREADY_EXISTS: i32 = -32011;
    /// Spec validation failed. `data` is a `SpecError`.
    pub const INVALID_SPEC: i32 = -32012;
    /// Already running, or the folder is held by another running agent.
    pub const CONFLICT: i32 = -32013;
    /// Max running agents reached and the caller did not ask to queue.
    pub const AT_CAPACITY: i32 = -32014;
    pub const NOT_RUNNING: i32 = -32015;
    /// The agent is bound to another machine.
    pub const WRONG_MACHINE: i32 = -32016;
    /// Not available on this platform or in this build.
    pub const UNSUPPORTED: i32 = -32017;
    /// The harness command is not installed on this machine.
    pub const HARNESS_NOT_INSTALLED: i32 = -32018;
    /// The login service manager (launchctl, systemctl) refused.
    pub const SERVICE_FAILED: i32 = -32019;
    /// The harness version is outside the supported matrix; the agent is paused.
    pub const HARNESS_UNSUPPORTED_VERSION: i32 = -32020;
    /// The harness broke the ACP contract (handshake failed, bad reply).
    pub const HARNESS_ERROR: i32 = -32021;
    /// The harness is turned off (`harness.set` with `enabled: false`).
    pub const HARNESS_DISABLED: i32 = -32022;
    /// The agent's trust policy refuses requests from this origin.
    pub const TRUST_REFUSED: i32 = -32023;
    /// A sandboxed session needs a stored harness token (`harness.login`).
    pub const HARNESS_NOT_SIGNED_IN: i32 = -32024;
    /// The git settings in the agent's folder changed since its last
    /// sandboxed session (hooks, core.hooksPath, includes, ...).
    pub const GIT_CONFIG_CHANGED: i32 = -32025;
    /// Another attached client drives the agent; this one watches read only.
    pub const NOT_DRIVER: i32 = -32026;
    /// The owner is not signed in to Cortadis on this machine (`cortadis login`).
    pub const NOT_SIGNED_IN: i32 = -32027;
    /// Cortadis refused or could not be reached; nothing changed locally.
    pub const REMOTE_FAILED: i32 = -32028;
}
