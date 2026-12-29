//! A small blocking client over the Unix socket, std only.
//!
//! Good enough for scripts, tests and simple CLI commands. Notifications that
//! arrive while waiting for a response are queued and returned by
//! [`Client::next_notification`].

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::handshake::{HelloParams, HelloResult};
use crate::methods::{Hello, Method};
use crate::rpc::{Id, Incoming, Notification, Request, RpcError};

#[derive(Debug)]
pub enum ClientError {
    Io(io::Error),
    /// The daemon answered with an error.
    Rpc(RpcError),
    /// The daemon sent something that is not valid protocol.
    Protocol(String),
    /// The daemon closed the connection.
    Closed,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Io(e) => write!(f, "{e}"),
            ClientError::Rpc(e) => write!(f, "{e}"),
            ClientError::Protocol(m) => write!(f, "protocol error: {m}"),
            ClientError::Closed => write!(f, "daemon closed the connection"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(e: io::Error) -> Self {
        ClientError::Io(e)
    }
}

impl ClientError {
    /// The JSON-RPC error code, if the daemon returned one.
    pub fn code(&self) -> Option<i32> {
        match self {
            ClientError::Rpc(e) => Some(e.code),
            _ => None,
        }
    }
}

pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: i64,
    queued: VecDeque<Notification>,
}

impl Client {
    /// Connect without a handshake.
    pub fn connect_raw(socket: impl AsRef<Path>) -> Result<Self, ClientError> {
        let writer = UnixStream::connect(socket)?;
        let reader = BufReader::new(writer.try_clone()?);
        Ok(Self {
            reader,
            writer,
            next_id: 1,
            queued: VecDeque::new(),
        })
    }

    /// Connect and send `daemon.hello` for this crate's version range.
    pub fn connect(
        socket: impl AsRef<Path>,
        client_name: &str,
    ) -> Result<(Self, HelloResult), ClientError> {
        let mut c = Self::connect_raw(socket)?;
        let hello = c.call::<Hello>(&HelloParams::new(client_name))?;
        Ok((c, hello))
    }

    pub fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.writer.set_read_timeout(t)
    }

    pub fn call<M: Method>(&mut self, params: &M::Params) -> Result<M::Result, ClientError> {
        let v = self.call_raw(M::NAME, to_params(params)?)?;
        serde_json::from_value(v).map_err(|e| ClientError::Protocol(e.to_string()))
    }

    pub fn call_raw(&mut self, method: &str, params: Value) -> Result<Value, ClientError> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&Request::new(Id::Num(id), method, params))?;
        loop {
            match self.read_incoming()? {
                Incoming::Notification(n) => self.queued.push_back(n),
                Incoming::Response(r) if r.id == Some(Id::Num(id)) => {
                    return r.into_result().map_err(ClientError::Rpc);
                }
                Incoming::Response(r) if r.id.is_none() => {
                    return Err(r
                        .into_result()
                        .err()
                        .map(ClientError::Rpc)
                        .unwrap_or_else(|| ClientError::Protocol("response without id".into())));
                }
                Incoming::Response(_) => {
                    return Err(ClientError::Protocol("response for another request".into()));
                }
            }
        }
    }

    /// Send a notification (no response expected).
    pub fn notify(&mut self, method: &str, params: Value) -> Result<(), ClientError> {
        self.send(&Notification::new(method, params))
    }

    /// Next queued or incoming notification. Blocks (subject to the read timeout).
    pub fn next_notification(&mut self) -> Result<Notification, ClientError> {
        if let Some(n) = self.queued.pop_front() {
            return Ok(n);
        }
        match self.read_incoming()? {
            Incoming::Notification(n) => Ok(n),
            Incoming::Response(_) => Err(ClientError::Protocol("unexpected response".into())),
        }
    }

    /// Write a raw line (for tests of malformed input).
    pub fn send_line(&mut self, line: &str) -> Result<(), ClientError> {
        self.writer.write_all(line.as_bytes())?;
        self.writer.write_all(b"\n")?;
        Ok(())
    }

    /// Read one raw line.
    pub fn read_line(&mut self) -> Result<String, ClientError> {
        let mut line = String::new();
        if self.reader.read_line(&mut line)? == 0 {
            return Err(ClientError::Closed);
        }
        Ok(line)
    }

    fn send<T: Serialize>(&mut self, msg: &T) -> Result<(), ClientError> {
        let mut buf = serde_json::to_vec(msg).map_err(|e| ClientError::Protocol(e.to_string()))?;
        buf.push(b'\n');
        self.writer.write_all(&buf)?;
        Ok(())
    }

    fn read_incoming(&mut self) -> Result<Incoming, ClientError> {
        let line = self.read_line()?;
        Incoming::parse(&line).map_err(|e| ClientError::Protocol(e.to_string()))
    }
}

fn to_params<T: Serialize>(p: &T) -> Result<Value, ClientError> {
    serde_json::to_value(p).map_err(|e| ClientError::Protocol(e.to_string()))
}
