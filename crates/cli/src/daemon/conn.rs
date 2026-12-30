//! Finding and talking to the local daemon.

use super::fail::{self, Failure};
use cortadis_daemon_protocol::client::Client;
use cortadis_daemon_protocol::methods::Method;
use cortadis_daemon_protocol::paths::Paths;
use std::path::PathBuf;

/// Name sent in `daemon.hello`.
pub fn client_name() -> String {
    format!("cortadis-cli {}", env!("CARGO_PKG_VERSION"))
}

/// Where the daemon's socket and files are. `--daemon-socket` (or
/// `CORTADIS_DAEMON_SOCKET`) wins; then the daemon's own rules (`CORTADIS_HOME`,
/// `CORTADIS_SOCKET`). `CORTADIS_SOCKET` is also the CLI's WebSocket URL, so a value
/// that looks like a URL is not taken as a socket path.
pub fn paths(explicit: Option<&PathBuf>) -> Result<Paths, Failure> {
    let root = Paths::from_env()
        .ok_or_else(|| {
            Failure::new("NO_HOME", fail::exit::ERROR, "cannot find a home directory")
                .hint("set CORTADIS_HOME")
        })?
        .root;
    let mut p = Paths::at(root);
    let env_socket = std::env::var_os("CORTADIS_SOCKET")
        .filter(|s| !s.is_empty() && !s.to_string_lossy().contains("://"))
        .map(PathBuf::from);
    if let Some(s) = explicit.cloned().or(env_socket) {
        p.socket = s;
    }
    Ok(p)
}

/// One connection, after the handshake.
pub struct Conn {
    pub client: Client,
    pub socket: String,
    pub daemon_version: String,
    pub protocol: u32,
}

impl Conn {
    pub fn open(socket: &std::path::Path) -> Result<Self, Failure> {
        let shown = socket.display().to_string();
        let (client, hello) = Client::connect(socket, &client_name())
            .map_err(|e| fail::from_client(e, &shown, None))?;
        Ok(Self {
            client,
            socket: shown,
            daemon_version: hello.daemon_version,
            protocol: hello.protocol_version,
        })
    }

    /// Call a method; errors become [`Failure`]s with hints about `agent`.
    pub fn call<M: Method>(
        &mut self,
        params: &M::Params,
        agent: Option<&str>,
    ) -> Result<M::Result, Failure> {
        self.client
            .call::<M>(params)
            .map_err(|e| fail::from_client(e, &self.socket, agent))
    }
}
