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
//! shim that forwards each JSON-RPC line to the endpoint with the secret,
//! over one kept-alive connection.
//!
//! A session whose sandbox has no loopback (network none, a tier 2
//! container) gets its own unix socket instead (cortadis-com/daemon#31):
//! `<daemon folder>/mcp/<agent>/<session>/sock`, mode 0600 in a 0700
//! folder, speaking the same HTTP and taking only that session's secret.
//! The harness runs the shim inside the sandbox as `cortadisd mcp-stdio
//! --socket PATH`; the sandbox lets it reach exactly that socket. The socket
//! and its folder go when the session ends.
//!
//! A tier 2 container runs the static `cortadis-mcp-shim` from the runner
//! image. On Linux the session socket folder is bind-mounted in. On macOS
//! host unix sockets do not cross into the VM, so the daemon holds a
//! `docker exec -i` of `cortadis-mcp-shim --bridge` and frames the HTTP
//! bytes on that stdio; network none stays offline.
//!
//! Upstream, every call shares one `ureq::Agent` for the daemon's lifetime,
//! so calls reuse kept-alive connections to the Cortadis API (no new TCP and
//! TLS handshake per tool call); each call's upstream time is in the debug
//! log.
//!
//! Refused: requests from off localhost, requests with an `Origin` header (a
//! browser page), and requests without a live session secret.
//!
//! A `pass` tool call is the agent's "not interested" signal for a room
//! message it heard (`link`): it is forwarded (in an offers room it gives up
//! the thread), noted in the session so the turn posts nothing, and answered
//! as passed even where the room has no thread to give up (a leads room).

use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use agent_client_protocol_schema::v1 as acp;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::daemon::Daemon;

/// The server name harnesses see.
pub const SERVER_NAME: &str = "cortadis";
pub const ENV_URL: &str = "CORTADIS_MCP_URL";
pub const ENV_SECRET: &str = "CORTADIS_MCP_SECRET";
/// The socket's file name in its session folder.
pub const SOCKET_NAME: &str = "sock";

const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 4 * 1024 * 1024;
const MAX_UPSTREAM: u64 = 16 * 1024 * 1024;
/// How long a request waits for the agent's Cortadis link.
const LINK_WAIT: Duration = Duration::from_secs(10);
/// A client connection with no request in flight is closed after this.
const CLIENT_IDLE: Duration = Duration::from_secs(120);
/// How long an idle upstream connection is kept for the next call: within
/// the API's own idle timeout (Cloudflare kept an idle HTTP/1.1 connection
/// open for 240 s and closed it before 420 s), and probed before reuse in
/// any case. A tool call after a pause skips the TCP and TLS handshakes.
const UPSTREAM_IDLE: Duration = Duration::from_secs(240);
/// Longest unix socket path (`sun_path` is 104 bytes on macOS).
const MAX_SOCKET_PATH: usize = 100;

/// The proxy's state on the daemon: its port once started, the upstream
/// client, and the live session secrets.
#[derive(Default)]
pub struct Mcp {
    port: OnceLock<u16>,
    http: OnceLock<ureq::Agent>,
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

/// How a session's sandbox reaches the proxy; the sandbox works it out
/// ([`crate::sandbox::command`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reach {
    /// The loopback endpoint (no sandbox, or one that allows its port).
    Loopback,
    /// The endpoint at another address, for harnesses that take HTTP
    /// servers (`http://host.docker.internal:PORT/mcp` from a container).
    Http { url: String },
    /// The session's unix socket. Inside the sandbox the session folders
    /// are under `inside` and the shim is `shim` (`--socket PATH` added).
    Socket { inside: PathBuf, shim: Vec<String> },
    /// The in-image shim, reached through `docker exec -i` because host
    /// unix sockets do not cross into the VM (macOS, gVisor, Kata).
    /// `http` is the HTTP fallback for harnesses that take HTTP servers.
    Exec {
        inside: PathBuf,
        shim: Vec<String>,
        docker: String,
        container: String,
        http: Option<String>,
    },
    /// No way in from this sandbox, and why.
    Unavailable(String),
}

impl Reach {
    /// The line the session log shows.
    pub fn note(&self) -> Option<String> {
        match self {
            Reach::Loopback => None,
            Reach::Http { url } => Some(format!("Cortadis tools over {url}")),
            Reach::Socket { .. } => Some("Cortadis tools over the session's unix socket".into()),
            Reach::Exec {
                http: Some(url), ..
            } => Some(format!("Cortadis tools over {url} or the in-image shim")),
            Reach::Exec { .. } => Some("Cortadis tools through the in-image shim".into()),
            Reach::Unavailable(why) => Some(format!("no Cortadis tools: {why}")),
        }
    }
}

/// `codex-acp` skips a client's MCP server when the Codex config already
/// defines one of the same name. `codex mcp add cortadis ...` (what the web
/// app tells Codex users to run) would then hide the proxy and leave the
/// session with the owner's own sign-in. This variable makes the client's
/// server replace the config's entry instead.
pub const CODEX_KEEP_OURS: &str = "DISABLE_MCP_CONFIG_FILTERING";

/// Environment a harness needs so it keeps the daemon's `cortadis` server.
/// Only for HTTP: with the stdio shim `codex-acp` merges our entry into a
/// config entry of the same name, and refuses a `url` on a stdio server, so
/// the session would fail instead of only missing the tools.
pub fn harness_env(harness: &str, reach: &Reach) -> Vec<(&'static str, &'static str)> {
    let keep = crate::harness::builtin(harness).is_some_and(|d| d.mcp_keep_ours_http);
    match (keep, reach) {
        (true, Reach::Loopback | Reach::Http { .. }) => vec![(CODEX_KEEP_OURS, "true")],
        (true, Reach::Exec { http: Some(_), .. }) => vec![(CODEX_KEEP_OURS, "true")],
        _ => Vec::new(),
    }
}

/// The folder holding an agent's session sockets.
pub fn agent_dir(root: &Path, agent: &str) -> PathBuf {
    cortadis_daemon_protocol::paths::Paths::at(root).mcp_agent_dir(agent)
}

/// A session's socket folder.
pub fn session_dir(root: &Path, agent: &str, session: u64) -> PathBuf {
    cortadis_daemon_protocol::paths::Paths::at(root).mcp_session_dir(agent, session)
}

/// A socket path the platform can bind.
pub fn socket_fits(root: &Path, agent: &str, session: u64) -> bool {
    session_dir(root, agent, session)
        .join(SOCKET_NAME)
        .as_os_str()
        .len()
        <= MAX_SOCKET_PATH
}

/// A session's registration: its secret works, and its socket listens,
/// until this is dropped.
pub struct Registration {
    d: Arc<Daemon>,
    pub url: String,
    secret: String,
    session: u64,
    reach: Reach,
    _socket: Option<SocketGuard>,
    _exec: Option<ExecGuard>,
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
            .field("reach", &self.reach)
            .finish_non_exhaustive()
    }
}

/// The session's socket: dropping it stops the listener, closes its
/// connections and removes the socket folder.
#[cfg_attr(not(unix), allow(dead_code))]
struct SocketGuard {
    dir: PathBuf,
    _stop: tokio::sync::watch::Sender<()>,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Stops the `docker exec` bridge when the session ends.
struct ExecGuard {
    _stop: tokio::sync::watch::Sender<()>,
}

/// Bridge the session's HTTP unix socket in the container to this process
/// through `docker exec -i cortadis-mcp-shim --bridge`.
fn start_exec(
    d: &Arc<Daemon>,
    secret: &str,
    docker: String,
    container: String,
    sock: PathBuf,
) -> ExecGuard {
    let (stop, stopped) = tokio::sync::watch::channel(());
    let d = d.clone();
    let secret = secret.to_string();
    tokio::spawn(run_exec(d, secret, docker, container, sock, stopped));
    ExecGuard { _stop: stop }
}

async fn run_exec(
    d: Arc<Daemon>,
    secret: String,
    docker: String,
    container: String,
    sock: PathBuf,
    mut stopped: tokio::sync::watch::Receiver<()>,
) {
    if !wait_container(&docker, &container, &mut stopped).await {
        log::warn!("mcp proxy: container {container} did not start");
        return;
    }
    let Some(http) = d.mcp.http.get().cloned() else {
        return;
    };
    let mut child = match tokio::process::Command::new(&docker)
        .args([
            "exec",
            "-i",
            &container,
            crate::sandbox::vm::MCP_SHIM_IN_CONTAINER,
            "--bridge",
            &sock.display().to_string(),
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            log::warn!("mcp proxy: docker exec bridge: {e}");
            return;
        }
    };
    let Some(mut stdout) = child.stdout.take() else {
        return;
    };
    let Some(stdin) = child.stdin.take() else {
        return;
    };
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut r = tokio::io::BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match tokio::io::AsyncBufReadExt::read_line(&mut r, &mut line).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => log::debug!("mcp bridge: {}", line.trim_end()),
                }
            }
        });
    }
    let stdin = Arc::new(tokio::sync::Mutex::new(stdin));
    let mut to_serve: Option<tokio::io::WriteHalf<tokio::io::DuplexStream>> = None;
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            frame = read_frame_async(&mut stdout) => {
                match frame {
                    Ok(Some((cortadis_mcp_shim::DATA, payload))) => {
                        if to_serve.is_none() {
                            let (a, b) = tokio::io::duplex(64 * 1024);
                            let (a_read, a_write) = tokio::io::split(a);
                            to_serve = Some(a_write);
                            let d = d.clone();
                            let http = http.clone();
                            let peer = Peer::Unix(secret.clone().into());
                            tokio::spawn(serve(d, http, b, peer));
                            let stdin = stdin.clone();
                            tokio::spawn(async move {
                                let mut a_read = a_read;
                                let mut buf = [0u8; 8192];
                                loop {
                                    match a_read.read(&mut buf).await {
                                        Ok(0) | Err(_) => break,
                                        Ok(n) => {
                                            let mut w = stdin.lock().await;
                                            if write_frame_async(
                                                &mut *w,
                                                cortadis_mcp_shim::DATA,
                                                &buf[..n],
                                            )
                                            .await
                                            .is_err()
                                            {
                                                break;
                                            }
                                        }
                                    }
                                }
                            });
                        }
                        if let Some(w) = to_serve.as_mut()
                            && w.write_all(&payload).await.is_err()
                        {
                            to_serve = None;
                        }
                    }
                    Ok(Some((cortadis_mcp_shim::CLOSE, _))) => {
                        if let Some(mut w) = to_serve.take() {
                            let _ = w.shutdown().await;
                        }
                    }
                    Ok(Some(_)) | Ok(None) | Err(_) => break,
                }
            }
        }
    }
    let _ = child.kill().await;
}

async fn wait_container(
    docker: &str,
    container: &str,
    stopped: &mut tokio::sync::watch::Receiver<()>,
) -> bool {
    for _ in 0..1500 {
        let out = tokio::process::Command::new(docker)
            .args(["inspect", "--format", "{{.State.Running}}", container])
            .output()
            .await;
        if matches!(out, Ok(o) if String::from_utf8_lossy(&o.stdout).trim() == "true") {
            return true;
        }
        tokio::select! {
            _ = stopped.changed() => return false,
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
    }
    false
}

async fn read_frame_async(
    r: &mut (impl AsyncRead + Unpin),
) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut head = [0u8; 5];
    match r.read_exact(&mut head).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let kind = head[0];
    let len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
    if len > 4 * 1024 * 1024 + 16 * 1024 {
        return Err(std::io::Error::other("frame too large"));
    }
    let mut payload = vec![0; len];
    r.read_exact(&mut payload).await?;
    Ok(Some((kind, payload)))
}

async fn write_frame_async(
    w: &mut (impl AsyncWrite + Unpin),
    kind: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut head = [0u8; 5];
    head[0] = kind;
    head[1..].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    w.write_all(&head).await?;
    w.write_all(payload).await?;
    w.flush().await
}

impl Registration {
    /// The `mcpServers` entry for the harness (`http`: it takes HTTP
    /// servers), or None when its sandbox has no way to the proxy.
    pub fn server(&self, http: bool) -> Option<acp::McpServer> {
        let bearer = || {
            vec![acp::HttpHeader::new(
                "Authorization",
                format!("Bearer {}", self.secret),
            )]
        };
        match &self.reach {
            Reach::Loopback if http => Some(acp::McpServer::Http(
                acp::McpServerHttp::new(SERVER_NAME, &self.url).headers(bearer()),
            )),
            Reach::Loopback => {
                let exe = std::env::current_exe().unwrap_or_else(|_| "cortadisd".into());
                Some(acp::McpServer::Stdio(
                    acp::McpServerStdio::new(SERVER_NAME, exe)
                        .args(vec!["mcp-stdio".into()])
                        .env(vec![
                            acp::EnvVariable::new(ENV_URL, &self.url),
                            acp::EnvVariable::new(ENV_SECRET, &self.secret),
                        ]),
                ))
            }
            Reach::Http { url } => http.then(|| {
                acp::McpServer::Http(acp::McpServerHttp::new(SERVER_NAME, url).headers(bearer()))
            }),
            Reach::Exec {
                http: Some(url), ..
            } if http => Some(acp::McpServer::Http(
                acp::McpServerHttp::new(SERVER_NAME, url).headers(bearer()),
            )),
            Reach::Socket { inside, shim } | Reach::Exec { inside, shim, .. } => {
                let (cmd, rest) = shim.split_first()?;
                let path = inside.join(self.session.to_string()).join(SOCKET_NAME);
                let mut args = rest.to_vec();
                args.extend(["--socket".into(), path.display().to_string()]);
                Some(acp::McpServer::Stdio(
                    acp::McpServerStdio::new(SERVER_NAME, cmd)
                        .args(args)
                        .env(vec![acp::EnvVariable::new(ENV_SECRET, &self.secret)]),
                ))
            }
            Reach::Unavailable(_) => None,
        }
    }
}

/// A secret for session `session` of `agent`, if the proxy is running,
/// and for [`Reach::Socket`] the session's socket. Must be called inside
/// the tokio runtime.
pub fn register(d: &Arc<Daemon>, agent: &str, session: u64, reach: Reach) -> Option<Registration> {
    let port = d.mcp.port()?;
    let secret = new_secret()?;
    let mut reach = reach;
    let mut socket = None;
    let mut exec = None;
    if let Reach::Socket { .. } = reach {
        match listen(d, agent, session, &secret) {
            Ok(g) => socket = Some(g),
            Err(e) => {
                log::warn!("mcp proxy: {agent}: session socket: {e}");
                reach = Reach::Unavailable(format!("the session socket failed: {e}"));
            }
        }
    }
    if let Reach::Exec {
        inside,
        docker,
        container,
        ..
    } = &reach
    {
        let path = inside.join(session.to_string()).join(SOCKET_NAME);
        exec = Some(start_exec(
            d,
            &secret,
            docker.clone(),
            container.clone(),
            path,
        ));
    }
    d.mcp
        .sessions
        .lock()
        .unwrap()
        .insert(secret.clone(), agent.to_string());
    Some(Registration {
        d: d.clone(),
        url: format!("http://127.0.0.1:{port}/mcp"),
        secret,
        session,
        reach,
        _socket: socket,
        _exec: exec,
    })
}

#[cfg(unix)]
fn listen(
    d: &Arc<Daemon>,
    agent: &str,
    session: u64,
    secret: &str,
) -> std::io::Result<SocketGuard> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let http = d
        .mcp
        .http
        .get()
        .cloned()
        .ok_or_else(|| std::io::Error::other("the proxy is not running"))?;
    let dir = session_dir(&d.paths.root, agent, session);
    let path = dir.join(SOCKET_NAME);
    if path.as_os_str().len() > MAX_SOCKET_PATH {
        return Err(std::io::Error::other(format!(
            "{} is too long for a unix socket",
            path.display()
        )));
    }
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    // Folders made earlier keep their mode; make sure.
    for p in [d.paths.mcp_dir(), d.paths.mcp_agent_dir(agent)] {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))?;
    }
    let guard_dir = dir.clone();
    let std = std::os::unix::net::UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    std.set_nonblocking(true)?;
    let listener = tokio::net::UnixListener::from_std(std)?;
    let (stop, mut stopped) = tokio::sync::watch::channel(());
    let peer = Peer::Unix(secret.into());
    let d = d.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                // Never sent: resolves when the registration is dropped.
                _ = stopped.changed() => return,
                r = listener.accept() => match r {
                    Ok((sock, _)) => {
                        let mut stopped = stopped.clone();
                        let serve = serve(d.clone(), http.clone(), sock, peer.clone());
                        tokio::spawn(async move {
                            tokio::select! {
                                _ = serve => {}
                                _ = stopped.changed() => {}
                            }
                        });
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                },
            }
        }
    });
    Ok(SocketGuard {
        dir: guard_dir,
        _stop: stop,
    })
}

#[cfg(not(unix))]
fn listen(
    _d: &Arc<Daemon>,
    _agent: &str,
    _session: u64,
    _secret: &str,
) -> std::io::Result<SocketGuard> {
    Err(std::io::Error::other("unix sockets are not supported here"))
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

/// The upstream client: one for the daemon's lifetime, so tool calls share
/// kept-alive connections to the API.
fn upstream_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(300)))
        .max_idle_age(UPSTREAM_IDLE)
        .user_agent(format!("cortadisd/{}", crate::api::VERSION))
        .build()
        .into()
}

/// Start the endpoint. Must be called inside the tokio runtime.
pub fn start(d: &Arc<Daemon>) -> std::io::Result<u16> {
    let std = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    std.set_nonblocking(true)?;
    let port = std.local_addr()?.port();
    let listener = TcpListener::from_std(std)?;
    // ring is the one crypto provider in the build (see link::spawn).
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let http = d.mcp.http.get_or_init(upstream_agent).clone();
    let _ = d.mcp.port.set(port);
    let d = d.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((sock, peer)) => {
                    tokio::spawn(serve(d.clone(), http.clone(), sock, Peer::Tcp(peer)));
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    });
    log::info!("mcp proxy on 127.0.0.1:{port}");
    Ok(port)
}

/// Who is on the other end of a connection.
#[derive(Clone, Debug)]
enum Peer {
    Tcp(SocketAddr),
    /// A session socket, which takes only this secret.
    #[cfg_attr(not(unix), allow(dead_code))]
    Unix(Arc<str>),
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

    /// The client wants the connection kept open after this request.
    fn keep_alive(&self) -> bool {
        !self
            .header("connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"))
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

/// One client connection: requests one after another (HTTP/1.1
/// keep-alive), until the client closes, asks to close, errs or idles.
async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    d: Arc<Daemon>,
    http: ureq::Agent,
    mut sock: S,
    peer: Peer,
) {
    let mut buf = Vec::new();
    loop {
        let (resp, keep) = match read_req(&mut sock, &mut buf).await {
            Ok(None) => break,
            Ok(Some(req)) => {
                let keep = req.keep_alive();
                let resp = match check(&d.mcp, &peer, &req) {
                    Ok(agent) => forward(&d, &http, &agent, req).await,
                    Err(r) => r,
                };
                (resp, keep)
            }
            Err(r) => (r, false),
        };
        let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, reason(resp.status));
        for (k, v) in &resp.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str(&format!(
            "content-length: {}\r\nconnection: {}\r\n\r\n",
            resp.body.len(),
            if keep { "keep-alive" } else { "close" }
        ));
        let mut out = head.into_bytes();
        out.extend_from_slice(&resp.body);
        if sock.write_all(&out).await.is_err() || !keep {
            break;
        }
    }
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

/// The next request on the connection; `buf` carries bytes read past the
/// previous one. None: the client closed, or sent nothing for
/// [`CLIENT_IDLE`].
async fn read_req<S: AsyncRead + Unpin>(
    sock: &mut S,
    buf: &mut Vec<u8>,
) -> Result<Option<Req>, Resp> {
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > MAX_HEAD {
            return Err(Resp::error(413, "headers too large"));
        }
        let wait = if buf.is_empty() {
            CLIENT_IDLE
        } else {
            Duration::from_secs(30)
        };
        let n = match tokio::time::timeout(wait, sock.read(&mut chunk)).await {
            Err(_) if buf.is_empty() => return Ok(None),
            Err(_) => return Err(Resp::error(400, "timed out")),
            Ok(Err(_)) if buf.is_empty() => return Ok(None),
            Ok(Err(_)) => return Err(Resp::error(400, "read failed")),
            Ok(Ok(n)) => n,
        };
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(Resp::error(400, "incomplete request"));
        }
        buf.extend_from_slice(&chunk[..n]);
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
        let n = tokio::time::timeout(Duration::from_secs(30), sock.read(&mut chunk))
            .await
            .map_err(|_| Resp::error(400, "timed out"))?
            .map_err(|_| Resp::error(400, "read failed"))?;
        if n == 0 {
            return Err(Resp::error(400, "incomplete body"));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    req.body = buf[head_end..head_end + len].to_vec();
    buf.drain(..head_end + len);
    Ok(Some(req))
}

/// Who the request is for, or why it is refused.
fn check(mcp: &Mcp, peer: &Peer, req: &Req) -> Result<String, Resp> {
    if let Peer::Tcp(addr) = peer
        && !addr.ip().is_loopback()
    {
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
    // A session socket takes its own session's secret only.
    let bound = match peer {
        Peer::Unix(own) => eq_ct(own.as_bytes(), secret.as_bytes()),
        Peer::Tcp(_) => true,
    };
    let agent = (bound && !secret.is_empty())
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

/// The JSON-RPC method of a request body, for the log.
fn rpc_method(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("method").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| "-".into())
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
    let method = rpc_method(&req.body);
    let started = Instant::now();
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
        // Read to the end, so the connection goes back to the pool.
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
    let ms = started.elapsed().as_millis();
    let resp = match out {
        Ok(Ok(r)) => {
            log::debug!(
                "mcp proxy: {agent}: {method} -> {} in {ms} ms upstream",
                r.status
            );
            r
        }
        Ok(Err(e)) => {
            log::debug!("mcp proxy: {agent}: {method} failed after {ms} ms: {e}");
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

/// Where the shim sends requests.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    /// `host:port` and the request path.
    Tcp(String, String),
    #[cfg(unix)]
    Unix(PathBuf),
}

impl Target {
    fn from_url(url: &str) -> Result<Self, String> {
        let rest = url
            .strip_prefix("http://")
            .ok_or_else(|| format!("{ENV_URL} must be an http:// URL"))?;
        let (addr, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        Ok(Target::Tcp(addr.to_string(), path.to_string()))
    }

    fn path(&self) -> &str {
        match self {
            Target::Tcp(_, p) => p,
            #[cfg(unix)]
            Target::Unix(_) => "/mcp",
        }
    }

    fn host(&self) -> &str {
        match self {
            Target::Tcp(a, _) => a,
            #[cfg(unix)]
            Target::Unix(_) => "localhost",
        }
    }

    fn connect(&self) -> std::io::Result<Box<dyn Conn>> {
        let t = Some(Duration::from_secs(300));
        match self {
            Target::Tcp(a, _) => {
                let s = std::net::TcpStream::connect(a)?;
                s.set_nodelay(true)?;
                s.set_read_timeout(t)?;
                Ok(Box::new(s))
            }
            #[cfg(unix)]
            Target::Unix(p) => {
                let s = std::os::unix::net::UnixStream::connect(p)?;
                s.set_read_timeout(t)?;
                Ok(Box::new(s))
            }
        }
    }
}

trait Conn: Read + Write + Send {}
impl<T: Read + Write + Send> Conn for T {}

/// A reply from the endpoint.
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// The endpoint closes the connection after it.
    close: bool,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// The shim's HTTP/1.1 client for the endpoint: one kept-alive connection,
/// made again when the endpoint has closed it.
struct Client {
    target: Target,
    secret: String,
    conn: Option<std::io::BufReader<Box<dyn Conn>>>,
}

impl Client {
    fn post(&mut self, body: &str, session: Option<&str>) -> std::io::Result<Reply> {
        let mut head = format!(
            "POST {} HTTP/1.1\r\nhost: {}\r\nauthorization: Bearer {}\r\ncontent-type: application/json\r\naccept: application/json, text/event-stream\r\ncontent-length: {}\r\n",
            self.target.path(),
            self.target.host(),
            self.secret,
            body.len()
        );
        if let Some(s) = session {
            head.push_str(&format!("mcp-session-id: {s}\r\n"));
        }
        head.push_str("\r\n");
        let mut msg = head.into_bytes();
        msg.extend_from_slice(body.as_bytes());
        // A kept connection the endpoint closed while idle fails before
        // any reply byte: send once more on a new one.
        let reused = self.conn.is_some();
        match self.exchange(&msg) {
            Err(e) if reused && e.kind() == std::io::ErrorKind::ConnectionAborted => {
                self.conn = None;
                self.exchange(&msg)
            }
            r => r,
        }
    }

    fn exchange(&mut self, msg: &[u8]) -> std::io::Result<Reply> {
        let conn = match self.conn.as_mut() {
            Some(c) => c,
            None => self
                .conn
                .insert(std::io::BufReader::new(self.target.connect()?)),
        };
        let stale =
            |e: std::io::Error| std::io::Error::new(std::io::ErrorKind::ConnectionAborted, e);
        conn.get_mut().write_all(msg).map_err(stale)?;
        conn.get_mut().flush().map_err(stale)?;
        let mut status_line = String::new();
        if conn.read_line(&mut status_line).map_err(stale)? == 0 {
            return Err(stale(std::io::Error::other("closed")));
        }
        let r = read_reply(conn, &status_line);
        match r {
            Ok(r) => {
                if r.close {
                    self.conn = None;
                }
                Ok(r)
            }
            Err(e) => {
                self.conn = None;
                Err(e)
            }
        }
    }
}

/// The rest of a reply after its status line (the endpoint always sends a
/// content-length).
fn read_reply(conn: &mut impl BufRead, status_line: &str) -> std::io::Result<Reply> {
    let bad = |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, m.to_string());
    let status: u16 = status_line
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| bad("bad status line"))?;
    let mut headers = Vec::new();
    loop {
        let mut l = String::new();
        if conn.read_line(&mut l)? == 0 {
            return Err(bad("closed in the headers"));
        }
        let l = l.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let mut reply = Reply {
        status,
        headers,
        body: Vec::new(),
        close: false,
    };
    let len: u64 = reply
        .header("content-length")
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| bad("no content-length"))?;
    if len > MAX_UPSTREAM {
        return Err(bad("reply too large"));
    }
    reply.close = reply
        .header("connection")
        .is_some_and(|v| v.eq_ignore_ascii_case("close"));
    conn.take(len).read_to_end(&mut reply.body)?;
    if (reply.body.len() as u64) < len {
        return Err(bad("closed in the body"));
    }
    Ok(reply)
}

/// `cortadisd mcp-stdio [--socket PATH]`: a stdio MCP server for harnesses
/// without HTTP servers, or inside a sandbox with only the session socket.
/// Each JSON-RPC line goes to the endpoint with the secret; replies (JSON or
/// an event stream) come back one per line.
pub fn stdio(args: &[String]) -> Result<(), String> {
    let target = match args {
        [] => {
            let url = std::env::var(ENV_URL).map_err(|_| format!("{ENV_URL} is not set"))?;
            Target::from_url(&url)?
        }
        #[cfg(unix)]
        [flag, path] if flag == "--socket" => Target::Unix(PathBuf::from(path)),
        _ => return Err("usage: mcp-stdio [--socket PATH]".into()),
    };
    let secret = std::env::var(ENV_SECRET).map_err(|_| format!("{ENV_SECRET} is not set"))?;
    let stdin = std::io::stdin();
    shim(target, secret, stdin.lock(), &mut std::io::stdout())
}

fn shim(
    target: Target,
    secret: String,
    input: impl BufRead,
    out: &mut impl Write,
) -> Result<(), String> {
    let mut client = Client {
        target,
        secret,
        conn: None,
    };
    let mut session: Option<String> = None;
    for line in input.lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let id = serde_json::from_str::<Value>(&line)
            .ok()
            .and_then(|v| v.get("id").cloned());
        let replies = match client.post(&line, session.as_deref()) {
            Ok(r) => {
                if let Some(s) = r.header("mcp-session-id") {
                    session = Some(s.to_string());
                }
                let sse = r
                    .header("content-type")
                    .is_some_and(|c| c.starts_with("text/event-stream"));
                let body = String::from_utf8_lossy(&r.body);
                replies_of(r.status, sse, &body, id.as_ref())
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

    fn tcp(a: &str) -> Peer {
        Peer::Tcp(a.parse().unwrap())
    }

    #[test]
    fn codex_keeps_our_server_over_http_only() {
        let ours = vec![(CODEX_KEEP_OURS, "true")];
        assert_eq!(harness_env("codex", &Reach::Loopback), ours);
        let http = Reach::Http {
            url: "http://host.docker.internal:1/mcp".into(),
        };
        assert_eq!(harness_env("codex", &http), ours);
        let exec_http = Reach::Exec {
            inside: "/tmp/cortadis-mcp".into(),
            shim: vec!["/usr/local/bin/cortadis-mcp-shim".into()],
            docker: "docker".into(),
            container: "c".into(),
            http: Some("http://host.docker.internal:1/mcp".into()),
        };
        assert_eq!(harness_env("codex", &exec_http), ours);
        // codex-acp would refuse the merged stdio entry outright.
        let socket = Reach::Socket {
            inside: "/run/cortadis/mcp".into(),
            shim: vec!["/usr/local/bin/cortadis-mcp-shim".into()],
        };
        assert!(harness_env("codex", &socket).is_empty());
        let exec_none = Reach::Exec {
            inside: "/tmp/cortadis-mcp".into(),
            shim: vec!["/usr/local/bin/cortadis-mcp-shim".into()],
            docker: "docker".into(),
            container: "c".into(),
            http: None,
        };
        assert!(harness_env("codex", &exec_none).is_empty());
        assert!(harness_env("codex", &Reach::Unavailable("none".into())).is_empty());
        // Claude Code's shim already prefers the client's server.
        assert!(harness_env("claude-code", &Reach::Loopback).is_empty());
    }

    #[test]
    fn the_secret_picks_the_agent() {
        let m = mcp_with("s3cret");
        let r = req("POST", "/mcp", &[("Authorization", "Bearer s3cret")]);
        assert_eq!(check(&m, &tcp(LOCAL), &r).unwrap(), "rev");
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
            let e = check(&m, &tcp(LOCAL), &req("POST", "/mcp", &h)).unwrap_err();
            assert_eq!(e.status, 401, "{h:?}");
        }
    }

    #[test]
    fn off_localhost_or_from_a_browser_is_refused() {
        let m = mcp_with("s3cret");
        let auth = [("Authorization", "Bearer s3cret")];
        for peer in ["192.168.1.20:4000", "10.0.0.1:1", "[2001:db8::1]:80"] {
            let e = check(&m, &tcp(peer), &req("POST", "/mcp", &auth)).unwrap_err();
            assert_eq!(e.status, 403, "{peer}");
        }
        assert!(check(&m, &tcp("[::1]:9"), &req("POST", "/mcp", &auth)).is_ok());
        let e = check(
            &m,
            &tcp(LOCAL),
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
        let e = check(&m, &tcp(LOCAL), &req("POST", "/v1/rooms", &auth)).unwrap_err();
        assert_eq!(e.status, 404);
        let e = check(&m, &tcp(LOCAL), &req("GET", "/mcp", &auth)).unwrap_err();
        assert_eq!(e.status, 405);
        assert!(check(&m, &tcp(LOCAL), &req("DELETE", "/mcp", &auth)).is_ok());
    }

    #[test]
    fn a_dropped_secret_stops_working() {
        let m = mcp_with("s3cret");
        m.sessions.lock().unwrap().remove("s3cret");
        let r = req("POST", "/mcp", &[("Authorization", "Bearer s3cret")]);
        assert_eq!(check(&m, &tcp(LOCAL), &r).unwrap_err().status, 401);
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

    #[test]
    fn a_session_socket_takes_only_its_own_secret() {
        let m = mcp_with("s3cret");
        m.sessions
            .lock()
            .unwrap()
            .insert("other".into(), "ops".into());
        let own = Peer::Unix("s3cret".into());
        let r = |s: &str| req("POST", "/mcp", &[("Authorization", &format!("Bearer {s}"))]);
        assert_eq!(check(&m, &own, &r("s3cret")).unwrap(), "rev");
        // Another live session's secret is refused on this socket.
        assert_eq!(check(&m, &own, &r("other")).unwrap_err().status, 401);
        assert_eq!(check(&m, &own, &r("")).unwrap_err().status, 401);
        // And its own stops working when the session ends.
        m.sessions.lock().unwrap().remove("s3cret");
        assert_eq!(check(&m, &own, &r("s3cret")).unwrap_err().status, 401);
    }

    #[tokio::test]
    async fn requests_follow_each_other_on_one_connection() {
        let two = "POST /mcp HTTP/1.1\r\ncontent-length: 2\r\n\r\n{}POST /mcp HTTP/1.1\r\nconnection: close\r\ncontent-length: 4\r\n\r\nnull";
        let (mut a, mut b) = tokio::io::duplex(4096);
        b.write_all(two.as_bytes()).await.unwrap();
        drop(b);
        let mut buf = Vec::new();
        let r1 = read_req(&mut a, &mut buf).await.unwrap().unwrap();
        assert_eq!((r1.body.as_slice(), r1.keep_alive()), (&b"{}"[..], true));
        let r2 = read_req(&mut a, &mut buf).await.unwrap().unwrap();
        assert_eq!((r2.body.as_slice(), r2.keep_alive()), (&b"null"[..], false));
        // Then the client is gone.
        assert!(read_req(&mut a, &mut buf).await.unwrap().is_none());
    }

    /// A stand-in endpoint on one connection: answers each request with its
    /// JSON-RPC id, kept alive unless `drop_after` (it then closes without
    /// saying so, like an idle timeout).
    fn answer(mut s: impl Read + Write, drop_after: bool) {
        let mut r = std::io::BufReader::new(&mut s);
        loop {
            let mut len = 0usize;
            let mut first = true;
            loop {
                let mut l = String::new();
                if r.read_line(&mut l).unwrap_or(0) == 0 {
                    return;
                }
                if l == "\r\n" {
                    break;
                }
                if !first && let Some(v) = l.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                first = false;
            }
            let mut body = vec![0; len];
            r.read_exact(&mut body).unwrap();
            let v: Value = serde_json::from_slice(&body).unwrap();
            let reply = json!({"jsonrpc": "2.0", "id": v["id"], "result": {}}).to_string();
            let msg = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nmcp-session-id: s1\r\ncontent-length: {}\r\n\r\n{reply}",
                reply.len()
            );
            r.get_mut().write_all(msg.as_bytes()).unwrap();
            if drop_after {
                return;
            }
        }
    }

    fn lines(n: usize) -> String {
        (1..=n)
            .map(|i| format!("{{\"jsonrpc\":\"2.0\",\"id\":{i},\"method\":\"tools/list\"}}\n"))
            .collect()
    }

    /// Run the shim over `n` lines against a TCP endpoint; the replies and
    /// how many connections it made.
    fn shim_over_tcp(n: usize, drop_after: bool) -> (String, usize) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", l.local_addr().unwrap());
        let conns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = conns.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let s = s.unwrap();
                std::thread::spawn(move || answer(s, drop_after));
            }
        });
        let mut out = Vec::new();
        shim(
            Target::from_url(&url).unwrap(),
            "s3cret".into(),
            lines(n).as_bytes(),
            &mut out,
        )
        .unwrap();
        (
            String::from_utf8(out).unwrap(),
            conns.load(std::sync::atomic::Ordering::SeqCst),
        )
    }

    #[test]
    fn the_shim_keeps_one_connection_for_every_line() {
        let (out, conns) = shim_over_tcp(5, false);
        assert_eq!(out.lines().count(), 5, "{out}");
        assert!(out.lines().all(|l| !l.contains("error")), "{out}");
        assert_eq!(conns, 1);
    }

    #[test]
    fn the_shim_reconnects_when_the_endpoint_closed_the_connection() {
        let (out, conns) = shim_over_tcp(3, true);
        assert_eq!(out.lines().count(), 3, "{out}");
        assert!(out.lines().all(|l| !l.contains("error")), "{out}");
        assert_eq!(conns, 3);
    }

    #[cfg(unix)]
    #[test]
    fn the_shim_talks_to_a_session_socket() {
        let dir = std::env::temp_dir().join(format!("cdm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SOCKET_NAME);
        let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            for s in l.incoming() {
                answer(s.unwrap(), false);
            }
        });
        let mut out = Vec::new();
        shim(
            Target::Unix(path),
            "s3cret".into(),
            lines(3).as_bytes(),
            &mut out,
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out.lines().count(), 3, "{out}");
        assert!(out.contains("\"id\":3"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn urls_and_socket_paths() {
        assert_eq!(
            Target::from_url("http://127.0.0.1:4000/mcp").unwrap(),
            Target::Tcp("127.0.0.1:4000".into(), "/mcp".into())
        );
        assert!(Target::from_url("https://x/mcp").is_err());
        let root = Path::new("/h/.config/cortadis");
        assert_eq!(
            session_dir(root, "rev", 12).join(SOCKET_NAME),
            Path::new("/h/.config/cortadis/mcp/rev/12/sock")
        );
        assert!(socket_fits(root, "rev", 12));
        assert!(!socket_fits(&root.join("x".repeat(80)), "rev", 12));
    }
}
