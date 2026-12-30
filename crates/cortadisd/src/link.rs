//! The Cortadis link (cortadis-com/daemon#6): one WebSocket from this daemon to
//! Cortadis, acting for every local agent that is in a room.
//!
//! The socket authenticates as the owner (the `cortadis` CLI's sign-in, read
//! from its credentials file and never copied), says `hello` to register this
//! machine, then `attach`es each agent with that agent's own token. Agent
//! tokens are minted with the owner's sign-in and kept in the OS keychain only.
//! Frames for an agent carry its ID (`rtp::machine`, spec section 5.6A).
//!
//! Room to session: a request or handoff assigned to the agent, or a mention of
//! it, becomes a prompt in its session, gated by the agent's trust policy
//! (`trust::prompt`) with the sender's origin; the agent's name, handle or
//! harness in a message's words counts as a mention. With `listen = all` (the
//! default) every other text message in its rooms reaches it too (unless the
//! sender is from outside the owner's orgs, or the agent is not running: then
//! it is context only, and never starts the agent), framed as
//! not addressed to it (or, for a greeting, a question to the room, or any
//! message not aimed at someone else when it is the room's only agent, as
//! said to whoever is listening, which it may answer briefly), with the last
//! few messages for context: it replies
//! only if it has something to add, and otherwise passes (the Cortadis `pass`
//! tool through the MCP proxy, or a reply of exactly [`PASS`]), which posts
//! nothing. Heard messages wait for [`DEBOUNCE`] of quiet and for the end of
//! the agent's turn, so a burst becomes one prompt. Messages from other agents
//! stop being heard after [`MAX_AGENT_STREAK`] agent messages in a row until a
//! person speaks (mentions still arrive; the server's leads gate and budget
//! stay the outer limit).
//! Session to room: the request is accepted, the room sees the agent's working
//! status while it runs, each decision becomes a card there (a permission or
//! plan: an approval block, approve or deny; a plan's changes: a reply to the
//! card; a question: a poll with its options, or a reply in the owner's own
//! words), and the turn's end posts a short done line with where the session
//! lives. The transcript stays on this machine.
//!
//! Exactly once: each request is marked `delivered` to the server and kept in
//! `state/link.json` (no secrets there), and every room is subscribed from the
//! last `seq` seen, so a reconnect delivers what queued and nothing twice.
//!
//! One task, event driven: daemon events, socket frames, the heartbeat (no more
//! often than every 30 s) and the reconnect timer (exponential backoff with
//! full jitter). REST calls run on the blocking pool.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use cortadis_daemon_protocol::FLAVOR;
use cortadis_daemon_protocol::agent::{AgentInfo, CortadisAgent, Listen, Origin};
use cortadis_daemon_protocol::decision::{Decision, DecisionAnswer, DecisionKind, plan};
use cortadis_daemon_protocol::events::{Event, OutputStream};
use cortadis_daemon_protocol::rpc::codes;
use futures_util::{SinkExt, StreamExt};
use rtp::machine::{self as wire, MachineClientFrame};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Message, http::HeaderValue};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::agents::{Prompt, WorkItem, now_unix};
use crate::config::Config;
use crate::daemon::Daemon;
use crate::decisions;

/// This build's server (production, or cortadis.dev in a `dev` build).
pub const DEFAULT_API: &str = FLAVOR.api_url;
/// The server's own floor for heartbeats.
const MIN_HEARTBEAT: Duration = Duration::from_secs(30);
/// How long `hello` may take.
const HELLO_TIMEOUT: Duration = Duration::from_secs(30);
/// A connection that lasted this long resets the backoff.
const STABLE: Duration = Duration::from_secs(60);
/// Typing renews at most this often per agent.
const TYPING_EVERY: Duration = Duration::from_secs(3);
/// Handled request IDs kept per agent.
const KEEP_HANDLED: usize = 2000;
const MAX_STATUS: usize = 120;
/// A room reply longer than this (characters) is cut at a line, well under
/// the server's 64 KiB message body.
const MAX_REPLY: usize = 16_000;
const NOT_SIGNED_IN: &str = "not signed in";
/// Heard messages wait this long after the last one before they are prompted.
pub const DEBOUNCE: Duration = Duration::from_secs(2);
/// ... but no longer than this after the first one.
const MAX_DEBOUNCE: Duration = Duration::from_secs(10);
/// Agent messages in a row (no person in between) still heard; later ones are
/// not, unless they mention the agent.
pub const MAX_AGENT_STREAK: u32 = 3;
/// Messages kept per room for context, and how many a prompt shows.
const RECENT: usize = 12;
const CONTEXT: usize = 5;
/// Heard messages in one prompt; older ones in a long backlog are skipped.
const MAX_BATCH: usize = 20;
const MAX_LINE: usize = 500;
/// A reply of exactly this (its last line) is a pass, for harnesses without tools.
pub const PASS: &str = "PASS";
/// The session line the MCP proxy writes when the agent calls `pass`.
pub const PASS_LINE: &str = "-- pass";

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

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
        let off = std::env::var("CORTADIS_LINK").is_ok_and(|v| v == "off" || v == "0");
        if off || !c.cortadis.enabled {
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

pub fn token_key(api: &str, agent: &str) -> String {
    format!("agent-token:{}:{agent}", host_of(api))
}

/// The API URL and token for a linked local agent (for the MCP proxy), if the
/// link is on and the agent has a Cortadis agent and a token.
pub fn credentials(d: &Daemon, local: &str) -> Option<(String, String)> {
    let s = Settings::from_config(&d.config)?;
    let id = match d.agents.info(local).ok().and_then(|i| i.cortadis) {
        Some(c) => c.id,
        None => load_state(d, &s.api_url).agents.get(local)?.id.clone(),
    };
    let token = d.secrets.get(&token_key(&s.api_url, &id)).ok().flatten()?;
    Some((s.api_url, token))
}

fn host_of(url: &str) -> &str {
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
    let dir = match std::env::var_os("CORTADIS_CONFIG_DIR").filter(|d| !d.is_empty()) {
        Some(d) => std::path::PathBuf::from(d),
        // The CLI's folder: `dev.cortadis`, `dev.cortadis-dev` in a dev build.
        None => dirs::config_dir()?.join(format!("dev.{}", FLAVOR.dir_name)),
    };
    let file = if is_dev(api) {
        dir.join("credentials.toml")
    } else {
        let key: String = host_of(api)
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        dir.join("servers").join(format!("{key}.toml"))
    };
    let text = std::fs::read_to_string(file).ok()?;
    let table: toml::Table = toml::from_str(&text).ok()?;
    table
        .get("token")
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

// State on disk (no secrets).

#[derive(Serialize, Deserialize, Default)]
struct State {
    /// The server this state is for; anything else starts over.
    #[serde(default)]
    api: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    machine: Option<String>,
    /// By local agent name.
    #[serde(default)]
    agents: BTreeMap<String, Linked>,
}

#[derive(Serialize, Deserialize, Default, Clone)]
struct Linked {
    /// The Cortadis agent ID and handle.
    id: String,
    handle: String,
    /// Room ID -> the last `seq` seen.
    #[serde(default)]
    rooms: BTreeMap<String, i64>,
    /// Room ID -> name, for messages.
    #[serde(default)]
    names: BTreeMap<String, String>,
    /// Requests already turned into prompts, oldest first.
    #[serde(default)]
    handled: VecDeque<String>,
}

/// A piece of room work in a session.
struct Item {
    local: String,
    agent: String,
    room: String,
    request: Option<String>,
    title: String,
    /// Heard, not addressed: no working status in the room, and nothing
    /// posted if it cannot start.
    quiet: bool,
}

/// A room message the agent heard without being addressed.
struct Heard {
    id: String,
    by: String,
    words: String,
    origin: Origin,
    /// It @-mentions someone else: said to them, not the room.
    to_others: bool,
}

/// What an agent hears in one room.
#[derive(Default)]
struct Ear {
    /// (message ID, "@who: words"), oldest first, for context.
    recent: VecDeque<(String, String)>,
    /// Agent text messages since a person last spoke.
    agent_streak: u32,
    /// Heard messages not prompted yet.
    batch: Vec<Heard>,
    skipped: usize,
    first_at: Option<Instant>,
    /// When the batch is prompted; None while it waits for the turn to end.
    due: Option<Instant>,
}

impl Ear {
    fn remember(&mut self, id: &str, line: String) {
        self.recent.push_back((id.to_string(), line));
        while self.recent.len() > RECENT {
            self.recent.pop_front();
        }
    }

    /// The last few messages before `before` (a message ID), oldest first.
    fn context(&self, before: &str) -> Vec<String> {
        let end = self
            .recent
            .iter()
            .position(|(id, _)| id == before)
            .unwrap_or(self.recent.len());
        let start = end.saturating_sub(CONTEXT);
        self.recent
            .range(start..end)
            .map(|(_, l)| l.clone())
            .collect()
    }
}

/// Settled cards kept for late answers.
const KEEP_SETTLED_CARDS: usize = 256;

/// A card posted for a daemon decision.
struct Card {
    decision: String,
    kind: DecisionKind,
    local: String,
    agent: String,
    room: String,
}

struct Link {
    d: Arc<Daemon>,
    s: Settings,
    http: ureq::Agent,
    state: State,
    /// Agent ID -> local name, while attached.
    attached: HashMap<String, String>,
    /// Agents whose attach was refused because they are bound elsewhere.
    elsewhere: HashMap<String, String>,
    /// Agents that already had their token re-minted once this connection.
    reminted: Vec<String>,
    /// Local agents whose `attach` is sent and not answered yet.
    pending: HashSet<String>,
    items: HashMap<String, Item>,
    /// Card message ID -> card; decision ID -> card message ID.
    cards: HashMap<String, Card>,
    card_of: HashMap<String, String>,
    /// Cards whose decision is settled, oldest first: kept a while so a late
    /// answer in the room hears who decided it and from where.
    settled: VecDeque<String>,
    /// The agent's reply lines since its last tool call in the turn, as the
    /// harness wrote them (blank lines, indentation and fences included).
    replies: HashMap<String, Vec<String>>,
    typed: HashMap<String, Instant>,
    machine_name: String,
    /// (local agent, room) -> what it heard there.
    ears: HashMap<(String, String), Ear>,
    /// (local agent, room) subscribed from scratch: the backfill is history,
    /// context only.
    backfill: HashSet<(String, String)>,
    /// Local agents that called `pass` in the current turn.
    passed: HashSet<String>,
    /// Trust decision ID -> (room, sender), to log the ones denied.
    approvals: HashMap<String, (String, String)>,
}

/// Start the link if it is on. It runs until the daemon exits.
pub fn spawn(d: &Arc<Daemon>) -> Option<tokio::task::JoinHandle<()>> {
    let s = Settings::from_config(&d.config)?;
    // ring is the one crypto provider in the build (no C toolchain needed);
    // the socket and the HTTP client both use the process default.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let events = d.subscribe();
    let http: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .user_agent(format!("cortadisd/{}", crate::api::VERSION))
        .build()
        .into();
    let state = load_state(d, &s.api_url);
    let link = Link {
        machine_name: d.machine.clone(),
        d: d.clone(),
        s,
        http,
        state,
        attached: HashMap::new(),
        elsewhere: HashMap::new(),
        reminted: Vec::new(),
        pending: HashSet::new(),
        items: HashMap::new(),
        cards: HashMap::new(),
        card_of: HashMap::new(),
        settled: VecDeque::new(),
        replies: HashMap::new(),
        typed: HashMap::new(),
        ears: HashMap::new(),
        backfill: HashSet::new(),
        passed: HashSet::new(),
        approvals: HashMap::new(),
    };
    log::info!("cortadis link: {} ({})", link.s.api_url, link.s.socket_url);
    Some(tokio::spawn(link.run(events)))
}

/// Keychain entries of the agent tokens the link stored, for a wipe.
pub fn keychain_entries(paths: &cortadis_daemon_protocol::paths::Paths) -> Vec<String> {
    let st: State = std::fs::read_to_string(paths.state_dir().join("link.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    st.agents
        .values()
        .map(|l| token_key(&st.api, &l.id))
        .collect()
}

fn state_path(d: &Daemon) -> std::path::PathBuf {
    d.paths.state_dir().join("link.json")
}

fn load_state(d: &Daemon, api: &str) -> State {
    let st: State = std::fs::read_to_string(state_path(d))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if st.api == api {
        st
    } else {
        State {
            api: api.to_string(),
            ..State::default()
        }
    }
}

async fn next_ws(ws: &mut Option<Ws>) -> Option<Result<Message, String>> {
    match ws {
        Some(w) => w.next().await.map(|r| r.map_err(|e| e.to_string())),
        None => std::future::pending().await,
    }
}

async fn sleep_opt(t: Option<Instant>) {
    match t {
        Some(t) => tokio::time::sleep_until(t).await,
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

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

/// `s` with line breaks and other control characters as spaces, so a log
/// entry stays one line.
fn one_line(s: &str) -> String {
    s.replace(char::is_control, " ")
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn origin_of(v: &Value) -> Option<Origin> {
    v.get(wire::ORIGIN_KEY)
        .and_then(Value::as_str)
        .and_then(|s| s.parse().ok())
}

impl Link {
    async fn run(mut self, mut events: broadcast::Receiver<Event>) {
        let mut ws: Option<Ws> = None;
        let mut retry_at = Some(Instant::now());
        let mut attempt = 0u32;
        let mut connected_at = Instant::now();
        let mut ping_at: Option<Instant> = None;
        loop {
            tokio::select! {
                ev = events.recv() => match ev {
                    Ok(e) => self.on_event(&mut ws, e).await,
                    Err(broadcast::error::RecvError::Lagged(n)) => log::warn!("cortadis link: missed {n} daemon events"),
                    Err(broadcast::error::RecvError::Closed) => return,
                },
                msg = next_ws(&mut ws) => {
                    let gone = match msg {
                        Some(Ok(Message::Text(t))) => {
                            match serde_json::from_str::<Value>(t.as_str()) {
                                Ok(v) => self.on_frame(&mut ws, v).await,
                                Err(_) => log::debug!("cortadis link: unreadable frame"),
                            }
                            false
                        }
                        Some(Ok(Message::Close(f))) => {
                            log::info!("cortadis link: server closed the socket ({:?})", f.map(|f| f.reason.to_string()));
                            true
                        }
                        Some(Ok(_)) => false,
                        Some(Err(e)) => { log::info!("cortadis link: socket error: {e}"); true }
                        None => true,
                    };
                    if gone {
                        ws = None;
                        ping_at = None;
                        self.attached.clear();
                        self.pending.clear();
                        if connected_at.elapsed() >= STABLE { attempt = 0; }
                        let wait = backoff(self.s.backoff_min, self.s.backoff_max, attempt);
                        attempt = attempt.saturating_add(1);
                        log::info!("cortadis link: reconnecting in {} ms", wait.as_millis());
                        retry_at = Some(Instant::now() + wait);
                    }
                }
                _ = sleep_opt(retry_at) => {
                    retry_at = None;
                    match self.connect().await {
                        Ok(w) => {
                            ws = Some(w);
                            connected_at = Instant::now();
                            ping_at = Some(Instant::now() + self.s.heartbeat);
                            self.attach_all(&mut ws).await;
                        }
                        Err(e) => {
                            // Signed out: nothing changes until `cortadis login`, so
                            // look again rarely instead of waking up.
                            let wait = if e.starts_with(NOT_SIGNED_IN) {
                                self.s.backoff_max
                            } else {
                                backoff(self.s.backoff_min, self.s.backoff_max, attempt)
                            };
                            attempt = attempt.saturating_add(1);
                            log::info!("cortadis link: {e}; retrying in {} ms", wait.as_millis());
                            retry_at = Some(Instant::now() + wait);
                        }
                    }
                }
                _ = sleep_opt(self.next_due()) => self.flush_due().await,
                _ = sleep_opt(ping_at) => {
                    // TODO: stretch the heartbeat on battery power.
                    ping_at = Some(Instant::now() + self.s.heartbeat);
                    self.send(&mut ws, json!({"op": "ping"})).await;
                }
            }
        }
    }

    fn save(&self) {
        let text = serde_json::to_string_pretty(&self.state).unwrap_or_default();
        let path = state_path(&self.d);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(tmp, path);
        }
    }

    // REST.

    async fn http(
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
    }

    fn token_key(&self, agent: &str) -> String {
        token_key(&self.s.api_url, agent)
    }

    /// The agent's token: the keychain's, or a new one minted with the owner's
    /// sign-in and put there. Never logged.
    async fn agent_token(&self, person: &str, agent: &str) -> Result<String, String> {
        let key = self.token_key(agent);
        if let Ok(Some(t)) = self.d.secrets.get(&key) {
            return Ok(t);
        }
        let minted = self
            .http(
                "POST",
                &format!("/agents/{agent}/tokens"),
                person,
                Some(json!({"label": format!("cortadis daemon on {}", self.machine_name)})),
            )
            .await?;
        let token = str_of(&minted, "token").to_string();
        if token.is_empty() {
            return Err("minting an agent token returned none".into());
        }
        self.d
            .secrets
            .set(&key, &token)
            .map_err(|e| format!("keychain: {e}"))?;
        log::info!("cortadis link: minted a token for agent {agent} (kept in the keychain)");
        Ok(token)
    }

    fn token_of(&self, agent: &str) -> Option<String> {
        self.d.secrets.get(&self.token_key(agent)).ok().flatten()
    }

    // Socket.

    async fn send(&self, ws: &mut Option<Ws>, frame: Value) {
        if let Some(w) = ws
            && let Err(e) = w.send(Message::Text(frame.to_string().into())).await
        {
            log::debug!("cortadis link: send failed: {e}");
        }
    }

    async fn send_as(&self, ws: &mut Option<Ws>, agent: &str, frame: Value) {
        match agent.parse::<rtp::AgentId>() {
            Ok(id) => self.send(ws, wire::scope(frame, &id)).await,
            Err(_) => log::warn!("cortadis link: bad agent id {agent}"),
        }
    }

    async fn connect(&mut self) -> Result<Ws, String> {
        let person = person_token(&self.s.api_url)
            .ok_or_else(|| format!("{NOT_SIGNED_IN}: run `cortadis login` for this server"))?;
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
        let (mut ws, _) = tokio_tungstenite::connect_async(req)
            .await
            .map_err(|e| format!("connecting to {}: {e}", self.s.socket_url))?;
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
                    if self.state.machine.as_deref() != Some(&id) {
                        self.state.machine = Some(id);
                        self.save();
                    }
                    return Ok(ws);
                }
                "error" => return Err(format!("hello refused: {}", str_of(&v, "message"))),
                _ => {}
            }
        }
    }

    /// The local agents the link acts for: every agent bound here, rooms or
    /// not (each one is a Cortadis agent).
    fn linkable(&self) -> Vec<AgentInfo> {
        self.d
            .agents
            .list(true)
            .into_iter()
            .filter(|a| a.machine == self.d.machine)
            .collect()
    }

    async fn attach_all(&mut self, ws: &mut Option<Ws>) {
        self.reminted.clear();
        for a in self.linkable() {
            if let Err(e) = self.attach(ws, &a).await {
                log::warn!("cortadis link: agent {}: {e}", a.spec.name);
            }
        }
    }

    /// The link's record for a local agent, by the Cortadis agent the daemon
    /// has for it (carried over a rename).
    fn linked_as(&mut self, name: &str, c: &CortadisAgent) -> Linked {
        if let Some(l) = self.state.agents.get_mut(name)
            && l.id == c.id
        {
            if l.handle != c.handle {
                l.handle = c.handle.clone();
                let l = l.clone();
                self.save();
                return l;
            }
            return l.clone();
        }
        let prior = self
            .state
            .agents
            .iter()
            .find(|(_, l)| l.id == c.id)
            .map(|(n, _)| n.clone());
        let mut l = prior
            .and_then(|n| self.state.agents.remove(&n))
            .unwrap_or_default();
        l.id = c.id.clone();
        l.handle = c.handle.clone();
        self.state.agents.insert(name.to_string(), l.clone());
        self.save();
        l
    }

    /// Make sure a local agent is a Cortadis agent, make sure it has a token,
    /// and attach it. An agent from before every agent was linked is found
    /// or created by name now and added to its spec's rooms; from then on the
    /// server's membership is the source of truth for its rooms.
    async fn attach(&mut self, ws: &mut Option<Ws>, a: &AgentInfo) -> Result<(), String> {
        let name = a.spec.name.clone();
        let person = person_token(&self.s.api_url).ok_or(NOT_SIGNED_IN)?;
        let linked = match (&a.cortadis, self.state.agents.get(&name).cloned()) {
            (Some(c), _) => self.linked_as(&name, c),
            (None, existing) => {
                let l = match existing {
                    Some(l) if !l.id.is_empty() => l,
                    _ => {
                        let list = self.http("GET", "/agents", &person, None).await?;
                        let suffix = format!("/{}", name.to_ascii_lowercase());
                        let found = crate::remote::items(&list, "agents")
                            .into_iter()
                            .find(|v| str_of(v, "handle").to_ascii_lowercase().ends_with(&suffix));
                        let v = match found {
                            Some(v) => v,
                            None => {
                                log::info!("cortadis link: creating Cortadis agent {name}");
                                self.http("POST", "/agents", &person, Some(json!({"name": name})))
                                    .await?
                            }
                        };
                        let l = Linked {
                            id: str_of(&v, "id").to_string(),
                            handle: str_of(&v, "handle").to_string(),
                            ..Linked::default()
                        };
                        if l.id.is_empty() {
                            return Err("the server returned no agent id".into());
                        }
                        self.state.agents.insert(name.clone(), l.clone());
                        self.save();
                        l
                    }
                };
                // Linked now: its spec's rooms go to Cortadis once.
                self.join_rooms(&person, &name, &l.handle, &a.spec.rooms)
                    .await;
                log::info!("cortadis link: {name} is {}", l.handle);
                crate::agents::set_link(
                    &self.d,
                    &name,
                    Some(CortadisAgent {
                        id: l.id.clone(),
                        handle: l.handle.clone(),
                    }),
                );
                l
            }
        };
        let token = self.agent_token(&person, &linked.id).await?;
        self.pending.insert(name);
        self.send(
            ws,
            json!({"op": "attach", "agent": linked.id, "token": token}),
        )
        .await;
        Ok(())
    }

    /// The agent's rooms on Cortadis, which are its rooms: the spec follows.
    async fn resolve_rooms(&mut self, local: &str) -> Vec<String> {
        let Some(l) = self.state.agents.get(local).cloned() else {
            return vec![];
        };
        let Some(token) = self.token_of(&l.id) else {
            return vec![];
        };
        let mine = match self.http("GET", "/rooms", &token, None).await {
            Ok(v) => crate::remote::items(&v, "rooms")
                .iter()
                .map(|r| (str_of(r, "id").to_string(), str_of(r, "name").to_string()))
                .collect::<Vec<_>>(),
            Err(e) => {
                log::warn!("cortadis link: listing rooms for {local}: {e}");
                return vec![];
            }
        };
        self.sync_rooms(local, &mine);
        mine.into_iter().map(|(id, _)| id).collect()
    }

    /// Record the agent's rooms as Cortadis has them; returns the ones new
    /// to the link (not subscribed yet).
    fn sync_rooms(&mut self, local: &str, rooms: &[(String, String)]) -> Vec<String> {
        let Some(e) = self.state.agents.get_mut(local) else {
            return vec![];
        };
        let mut new = Vec::new();
        for (id, name) in rooms {
            if !e.rooms.contains_key(id) {
                new.push(id.clone());
            }
            e.names.insert(id.clone(), name.clone());
            e.rooms.entry(id.clone()).or_insert(0);
        }
        e.rooms.retain(|id, _| rooms.iter().any(|(r, _)| r == id));
        e.names.retain(|id, _| rooms.iter().any(|(r, _)| r == id));
        self.save();
        let names = rooms.iter().map(|(_, n)| format!("#{n}")).collect();
        crate::agents::set_rooms(&self.d, local, names);
        new
    }

    /// Add a newly linked agent to its spec's rooms, best effort.
    async fn join_rooms(&self, person: &str, local: &str, handle: &str, want: &[String]) {
        if want.is_empty() {
            return;
        }
        let rooms = match self.http("GET", "/rooms", person, None).await {
            Ok(v) => crate::remote::items(&v, "rooms"),
            Err(e) => {
                log::warn!("cortadis link: listing rooms for {local}: {e}");
                return;
            }
        };
        for w in want {
            let bare = w.trim_start_matches('#');
            let Some(room) = rooms
                .iter()
                .find(|r| str_of(r, "id") == w || str_of(r, "name").eq_ignore_ascii_case(bare))
            else {
                log::warn!("cortadis link: {local}: no room {w} on Cortadis");
                continue;
            };
            let id = str_of(room, "id");
            match self
                .http(
                    "POST",
                    &format!("/rooms/{id}/members"),
                    person,
                    Some(json!({"handle": handle})),
                )
                .await
            {
                Ok(_) => log::info!("cortadis link: added {local} to #{bare}"),
                Err(e) if e.contains("HTTP 409") => {}
                Err(e) => log::warn!("cortadis link: adding {local} to #{bare}: {e}"),
            }
        }
    }
    async fn subscribe_all(&mut self, ws: &mut Option<Ws>, local: &str) {
        let ids = self.resolve_rooms(local).await;
        let Some(l) = self.state.agents.get(local).cloned() else {
            return;
        };
        for id in ids {
            let after = l.rooms.get(&id).copied().unwrap_or(0);
            if after == 0 {
                self.backfill.insert((local.to_string(), id.clone()));
            }
            self.send_as(
                ws,
                &l.id,
                json!({"op": "subscribe", "room": id, "after": after}),
            )
            .await;
        }
    }

    fn local_of(&self, agent: &str) -> Option<String> {
        self.attached.get(agent).cloned().or_else(|| {
            self.state
                .agents
                .iter()
                .find(|(_, l)| l.id == agent)
                .map(|(n, _)| n.clone())
        })
    }

    // Frames from the server.

    async fn on_frame(&mut self, ws: &mut Option<Ws>, frame: Value) {
        let origin = origin_of(&frame);
        let (agent, frame) = match wire::unscope(frame) {
            Ok((a, f)) => (a.map(|a| a.to_string()), f),
            Err(e) => {
                log::debug!("cortadis link: {e}");
                return;
            }
        };
        let op = str_of(&frame, "op").to_string();
        match (op.as_str(), agent) {
            ("attached", Some(agent)) => {
                let Some(local) = self.local_of(&agent) else {
                    return;
                };
                log::info!(
                    "cortadis link: {local} attached ({} queued)",
                    frame.get("queued").and_then(Value::as_u64).unwrap_or(0)
                );
                self.elsewhere.remove(&local);
                self.pending.remove(&local);
                self.attached.insert(agent, local.clone());
                self.subscribe_all(ws, &local).await;
            }
            ("detached", Some(agent)) => {
                let reason = str_of(&frame, "reason").to_string();
                let local = self.attached.remove(&agent);
                log::info!("cortadis link: {local:?} detached ({reason})");
                if reason == "revoked"
                    && let Some(local) = local
                {
                    self.reattach(ws, &agent, &local).await;
                }
            }
            ("error", agent) => self.on_error(ws, agent, &frame).await,
            // Its rooms, sent on attach and whenever its membership changes
            // anywhere: the spec follows, and new rooms are subscribed.
            ("inbox", Some(agent)) => {
                let Some(local) = self.local_of(&agent) else {
                    return;
                };
                let Some(list) = frame.get("rooms").and_then(Value::as_array) else {
                    return;
                };
                let rooms: Vec<(String, String)> = list
                    .iter()
                    .map(|r| (str_of(r, "id").to_string(), str_of(r, "name").to_string()))
                    .filter(|(id, _)| !id.is_empty())
                    .collect();
                let new = self.sync_rooms(&local, &rooms);
                if self.attached.contains_key(&agent) {
                    for id in new {
                        log::info!("cortadis link: {local} joined room {id}");
                        self.backfill.insert((local.clone(), id.clone()));
                        self.send_as(
                            ws,
                            &agent,
                            json!({"op": "subscribe", "room": id, "after": 0}),
                        )
                        .await;
                    }
                }
            }
            // Removed from a room (anywhere).
            ("unsubscribed", Some(agent)) => {
                let Some(local) = self.local_of(&agent) else {
                    return;
                };
                let room = str_of(&frame, "room").to_string();
                let Some(l) = self.state.agents.get(&local) else {
                    return;
                };
                let rooms: Vec<(String, String)> = l
                    .names
                    .iter()
                    .filter(|(id, _)| **id != room)
                    .map(|(id, n)| (id.clone(), n.clone()))
                    .collect();
                log::info!("cortadis link: {local} left room {room}");
                self.sync_rooms(&local, &rooms);
            }
            ("subscribed", Some(agent)) => {
                if let Some(local) = self.local_of(&agent)
                    && let Some(l) = self.state.agents.get_mut(&local)
                {
                    let room = str_of(&frame, "room").to_string();
                    let seq = frame.get("seq").and_then(Value::as_i64).unwrap_or(0);
                    let last = l.rooms.entry(room.clone()).or_insert(0);
                    *last = (*last).max(seq);
                    self.save();
                    self.backfill.remove(&(local, room));
                }
            }
            ("request", Some(agent)) => {
                if let Some(req) = frame.get("request") {
                    self.on_request(ws, &agent, origin, req.clone()).await;
                }
            }
            ("event", Some(agent)) => {
                if let Some(m) = frame.get("message") {
                    self.on_message(ws, &agent, origin, m.clone()).await;
                }
            }
            _ => {}
        }
    }

    async fn on_error(&mut self, ws: &mut Option<Ws>, agent: Option<String>, frame: &Value) {
        let code = str_of(frame, "code");
        let op = str_of(frame, "op_ref");
        let msg = str_of(frame, "message");
        let Some(agent) = agent else {
            log::warn!("cortadis link: {op} failed: {code} {msg}");
            return;
        };
        let Some(local) = self.local_of(&agent) else {
            return;
        };
        if op == "attach" {
            self.pending.remove(&local);
        }
        match (op, code) {
            ("attach", "conflict") => {
                log::warn!("cortadis link: {local} is bound to another machine: {msg}");
                self.elsewhere.insert(local, msg.to_string());
            }
            ("attach", "unauthenticated" | "forbidden") => {
                self.reattach(ws, &agent, &local).await;
            }
            _ => log::debug!("cortadis link: {local}: {op} failed: {code} {msg}"),
        }
    }

    /// The agent's token stopped working: mint a new one, once per connection.
    async fn reattach(&mut self, ws: &mut Option<Ws>, agent: &str, local: &str) {
        if self.reminted.iter().any(|a| a == agent) {
            log::warn!("cortadis link: {local}: the server keeps refusing its token");
            return;
        }
        self.reminted.push(agent.to_string());
        let _ = self.d.secrets.delete(&self.token_key(agent));
        if let Ok(info) = self.d.agents.info(local)
            && let Err(e) = self.attach(ws, &info).await
        {
            log::warn!("cortadis link: {local}: {e}");
        }
    }

    async fn on_request(
        &mut self,
        ws: &mut Option<Ws>,
        agent: &str,
        origin: Option<Origin>,
        req: Value,
    ) {
        let Some(local) = self.local_of(agent) else {
            return;
        };
        let id = str_of(&req, "id").to_string();
        let status = str_of(&req, "status");
        let assigned = str_of(&req, "assignee") == agent;
        let handoff = req.get("handoff").is_some_and(|h| !h.is_null());
        let fresh = status == "open" || (status == "accepted" && handoff);
        if id.is_empty() || !assigned || !fresh {
            return;
        }
        let Some(l) = self.state.agents.get_mut(&local) else {
            return;
        };
        if l.handled.iter().any(|h| h == &id) {
            // Already a prompt: just make sure the server knows.
            self.send_as(ws, agent, json!({"op": "delivered", "request": id}))
                .await;
            return;
        }
        l.handled.push_back(id.clone());
        while l.handled.len() > KEEP_HANDLED {
            l.handled.pop_front();
        }
        let room = str_of(&req, "room").to_string();
        let room_name = l.names.get(&room).cloned();
        self.save();
        self.send_as(ws, agent, json!({"op": "delivered", "request": id}))
            .await;

        let title = str_of(&req, "title").to_string();
        let by = str_of(&req, "requester_handle").to_string();
        let mut text = title.clone();
        if let Some(details) = req.get("details").and_then(Value::as_str) {
            text.push_str("\n\n");
            text.push_str(details);
        }
        if let Some(h) = req.get("handoff").filter(|h| !h.is_null()) {
            text.push_str("\n\nHanded to you with these directions:\n");
            text.push_str(&serde_json::to_string_pretty(h).unwrap_or_default());
        }
        text.push_str(&format!(
            "\n\n(Cortadis request {id} from {by} in {}. Your result goes back to the room when this turn ends.)",
            room_name.map(|n| format!("#{n}")).unwrap_or_else(|| room.clone())
        ));
        let item_id = format!("req:{id}");
        self.items.insert(
            item_id.clone(),
            Item {
                local: local.clone(),
                agent: agent.to_string(),
                room: room.clone(),
                request: Some(id.clone()),
                title: title.clone(),
                quiet: false,
            },
        );
        if let Some(token) = self.token_of(agent)
            && let Err(e) = self
                .http(
                    "POST",
                    &format!("/requests/{id}"),
                    &token,
                    Some(json!({"status": "accepted"})),
                )
                .await
        {
            log::debug!("cortadis link: accepting {id}: {e}");
        }
        self.prompt(&local, text, origin, item_id, &room, &by).await;
    }

    fn room_name(&self, local: &str, room: &str) -> String {
        self.state
            .agents
            .get(local)
            .and_then(|l| l.names.get(room).cloned())
            .unwrap_or_else(|| room.to_string())
    }

    /// One line in the daemon log and in the agent's session log.
    fn note(&self, local: &str, level: log::Level, line: &str) {
        let line = one_line(&self.d.redact.apply(line));
        log::log!(level, "cortadis link: {local}: {line}");
        // An agent removed or renamed meanwhile gets no new log file.
        let Ok(info) = self.d.agents.info(local) else {
            return;
        };
        crate::agents::session_log(
            &self.d,
            local,
            info.session.map(|s| s.id),
            OutputStream::Daemon,
            &format!("-- {line}"),
        );
    }

    /// Why a room message did not become a prompt. Its words stay out.
    fn dropped(&self, local: &str, room: &str, by: &str, why: &str) {
        let room_name = self.room_name(local, room);
        let by = if by.is_empty() { "unknown sender" } else { by };
        self.note(
            local,
            log::Level::Info,
            &format!("dropped message from {by} in #{room_name}: {why}"),
        );
    }

    async fn prompt(
        &mut self,
        local: &str,
        text: String,
        origin: Option<Origin>,
        item: String,
        room: &str,
        by: &str,
    ) {
        let by = Some(by.to_string()).filter(|b| !b.is_empty());
        let p = Prompt {
            text,
            origin: Some(origin.unwrap_or(Origin::Outside)),
            item: Some(WorkItem {
                id: item.clone(),
                room: Some(room.to_string()),
                requested_by: by.clone(),
            }),
        };
        let sender = by.clone().unwrap_or_default();
        // The agent's trust policy decides: deliver, ask first, or refuse.
        if let Err(e) = crate::trust::prompt(&self.d, local, p, true, by) {
            if e.code == codes::TRUST_REFUSED {
                self.dropped(
                    local,
                    room,
                    &sender,
                    &format!("trust refused ({})", e.message),
                );
            } else {
                log::warn!("cortadis link: {local}: cannot take {item}: {}", e.message);
            }
            let Some(it) = self.items.remove(&item) else {
                return;
            };
            if it.quiet {
                return;
            }
            // Refused by the trust policy: decline the request, with the reason.
            if e.code == codes::TRUST_REFUSED
                && let (Some(req), Some(token)) = (&it.request, self.token_of(&it.agent))
            {
                let body = json!({"status": "declined", "note": e.message});
                match self
                    .http("POST", &format!("/requests/{req}"), &token, Some(body))
                    .await
                {
                    Ok(_) => return,
                    Err(err) => log::debug!("cortadis link: declining {req}: {err}"),
                }
            }
            let msg = format!("Could not start on \"{}\": {}", it.title, e.message);
            self.post_text(&it.agent, &it.room, &msg, None).await;
        }
    }

    async fn on_message(
        &mut self,
        ws: &mut Option<Ws>,
        agent: &str,
        origin: Option<Origin>,
        m: Value,
    ) {
        let Some(local) = self.local_of(agent) else {
            return;
        };
        let room = str_of(&m, "room").to_string();
        let seq = m.get("seq").and_then(Value::as_i64).unwrap_or(0);
        if let Some(l) = self.state.agents.get_mut(&local) {
            let last = l.rooms.entry(room.clone()).or_insert(0);
            if seq <= *last {
                return;
            }
            *last = seq;
            self.save();
        }
        let kind = str_of(&m, "type").to_string();
        let from = str_of(&m, "from").to_string();
        let own = from == agent;
        let from_agent = from.parse::<rtp::AgentId>().is_ok();
        let by = str_of(&m, "from_handle").to_string();
        let words = m
            .pointer("/body/text")
            .and_then(Value::as_str)
            .unwrap_or_else(|| str_of(&m, "summary"))
            .to_string();
        let msg_id = str_of(&m, "id").to_string();

        // Context and the agent streak see every message, the agent's own too.
        let key = (local.clone(), room.clone());
        let ear = self.ears.entry(key.clone()).or_default();
        if from.parse::<rtp::PersonId>().is_ok()
            && matches!(kind.as_str(), "text" | "block" | "action")
        {
            ear.agent_streak = 0;
        }
        if kind == "text" {
            if from_agent {
                ear.agent_streak = ear.agent_streak.saturating_add(1);
            }
            let who = if own {
                format!("{by} (you)")
            } else {
                by.clone()
            };
            // Outside words never reach the session as context: only a
            // mention or request from outside does, through the trust policy.
            if own || origin != Some(Origin::Outside) {
                ear.remember(&msg_id, format!("{who}: {}", truncate(&words, MAX_LINE)));
            }
        }
        let streak = ear.agent_streak;
        let sender = if by.is_empty() {
            from.clone()
        } else {
            by.clone()
        };

        if own {
            if kind == "text" {
                self.dropped(&local, &room, &sender, "own message");
            }
            return;
        }
        if kind == "action" {
            let target = str_of(&m, "correlation_id").to_string();
            if self.cards.contains_key(&target) {
                self.on_card_answer(&target, &m, origin).await;
            }
            return;
        }
        // A reply to this agent's plan or question card: the plan's changes,
        // the question's answer. While it waits only the owner's counts;
        // afterwards others' replies are ordinary messages.
        let target = str_of(&m, "correlation_id").to_string();
        if kind == "text"
            && self.cards.get(&target).is_some_and(|c| {
                c.agent == agent
                    && matches!(c.kind, DecisionKind::Plan | DecisionKind::Question)
                    && (origin == Some(Origin::Owner) || self.card_of.contains_key(&c.decision))
            })
        {
            self.on_card_answer(&target, &m, origin).await;
            return;
        }
        let mentions: Vec<&str> = m
            .get("mentions")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if kind != "text" {
            return;
        }
        let Ok(info) = self.d.agents.info(&local) else {
            return;
        };
        let handle = self
            .state
            .agents
            .get(&local)
            .map(|l| l.handle.clone())
            .unwrap_or_default();
        // Its name, handle or harness in the words ("Claude Code, can you
        // hear me") is a mention too; from other agents only while they are
        // still heard, so two agents naming each other cannot loop.
        let named = names_it(&words, &names_of(&info, &handle))
            && !(from_agent && streak > MAX_AGENT_STREAK);
        let mentioned = mentions.contains(&agent) || named;
        let to_others = !mentions.is_empty();
        let room_name = self
            .state
            .agents
            .get(&local)
            .and_then(|l| l.names.get(&room).cloned())
            .unwrap_or_else(|| room.clone());
        let _ = ws;

        if mentioned {
            // Heard messages still waiting are in the context now.
            let ear = self.ears.get_mut(&key).expect("inserted above");
            ear.batch.clear();
            ear.skipped = 0;
            ear.first_at = None;
            ear.due = None;
            let context = ear.context(&msg_id);
            let id = format!("mention:{msg_id}");
            self.items.insert(
                id.clone(),
                Item {
                    local: local.clone(),
                    agent: agent.to_string(),
                    room: room.clone(),
                    request: None,
                    title: truncate(&words, 80),
                    quiet: false,
                },
            );
            let mut text = format!(
                "{words}\n\n({by} mentioned you in #{room_name}. Your reply goes back to the room when this turn ends.)"
            );
            if !context.is_empty() {
                text.push_str(&format!(
                    "\n\nEarlier in #{room_name}, oldest first:\n{}",
                    context.join("\n")
                ));
            }
            self.prompt(&local, text, origin, id, &room, &by).await;
            return;
        }

        // Not addressed: heard, if the agent listens to everything, the
        // sender is not from outside (dropped, only logged: no prompt, no trust
        // decision) and the agent is running (chatter never starts it; what
        // it missed is context for its next prompt).
        if info.spec.listen == Listen::Mentions {
            self.dropped(&local, &room, &sender, "listen=mentions");
            return;
        }
        if self.backfill.contains(&key) {
            self.dropped(&local, &room, &sender, "history replay");
            return;
        }
        // The server places every sender; one it couldn't place counts as outside.
        let Some(origin) = origin.filter(|o| *o != Origin::Outside) else {
            let why = match origin {
                Some(_) => "outside origin",
                None => "outside origin (the server sent none)",
            };
            self.dropped(&local, &room, &sender, why);
            return;
        };
        if !running(&info) {
            let why = format!("agent not running ({:?})", info.state);
            self.dropped(&local, &room, &sender, &why);
            return;
        }
        if from_agent && streak > MAX_AGENT_STREAK {
            let why = format!("agent-loop cap ({streak} agent messages in a row)");
            self.dropped(&local, &room, &sender, &why);
            return;
        }
        log::debug!("cortadis link: {local}: heard {by} in #{room_name}");
        let ear = self.ears.get_mut(&key).expect("inserted above");
        ear.batch.push(Heard {
            id: msg_id,
            by,
            words,
            origin,
            to_others,
        });
        if ear.batch.len() > MAX_BATCH {
            ear.batch.remove(0);
            ear.skipped += 1;
        }
        let now = Instant::now();
        let first = *ear.first_at.get_or_insert(now);
        ear.due = Some((now + DEBOUNCE).min(first + MAX_DEBOUNCE));
    }

    /// When the next heard batch is due.
    fn next_due(&self) -> Option<Instant> {
        self.ears.values().filter_map(|e| e.due).min()
    }

    /// Prompt the heard batches that are due, unless their agent is mid-turn:
    /// those wait for the turn to end.
    async fn flush_due(&mut self) {
        let now = Instant::now();
        let due: Vec<(String, String)> = self
            .ears
            .iter()
            .filter(|(_, e)| e.due.is_some_and(|t| t <= now))
            .map(|(k, _)| k.clone())
            .collect();
        for key in due {
            let info = self.d.agents.info(&key.0).ok();
            if !info.as_ref().is_some_and(running) {
                // Stopped meanwhile: the batch stays as context only.
                if let Some(e) = self.ears.get_mut(&key) {
                    let batch = std::mem::take(&mut e.batch);
                    e.skipped = 0;
                    e.first_at = None;
                    e.due = None;
                    for h in batch {
                        self.dropped(&key.0, &key.1, &h.by, "agent not running");
                    }
                }
                continue;
            }
            let busy = info
                .and_then(|i| i.session)
                .is_some_and(|s| s.busy || s.queued_prompts > 0);
            if busy {
                if let Some(e) = self.ears.get_mut(&key) {
                    e.due = None;
                }
                continue;
            }
            self.hear(&key).await;
        }
    }

    /// The agent's turn ended (or its session did): its waiting batches go now.
    fn release(&mut self, local: &str) {
        let now = Instant::now();
        for ((l, _), e) in self.ears.iter_mut() {
            if l == local && !e.batch.is_empty() && e.due.is_none() {
                e.due = Some(now);
            }
        }
    }

    /// One prompt for everything the agent heard in a room since it last did.
    async fn hear(&mut self, key: &(String, String)) {
        let (local, room) = key;
        log::debug!("cortadis link: {local}: prompting what it heard in {room}");
        let Some(agent) = self.state.agents.get(local).map(|l| l.id.clone()) else {
            return;
        };
        let room_name = self
            .state
            .agents
            .get(local)
            .and_then(|l| l.names.get(room).cloned())
            .unwrap_or_else(|| room.clone());
        let Some(ear) = self.ears.get_mut(key) else {
            return;
        };
        ear.due = None;
        ear.first_at = None;
        let batch = std::mem::take(&mut ear.batch);
        let skipped = std::mem::take(&mut ear.skipped);
        let (Some(first), Some(last)) = (batch.first(), batch.last()) else {
            return;
        };
        // The least trusted sender decides what the trust policy does.
        let origin = batch
            .iter()
            .map(|h| h.origin)
            .min_by_key(|o| match o {
                Origin::Outside => 0,
                Origin::Org => 1,
                Origin::Owner => 2,
            })
            .unwrap_or(Origin::Outside);
        let mut senders: Vec<&str> = Vec::new();
        for h in &batch {
            if !senders.contains(&h.by.as_str()) {
                senders.push(&h.by);
            }
        }
        let by = senders.join(", ");
        // Said to whoever is listening: a greeting or a question to the
        // room, or anything not aimed at someone else when this agent is
        // the only one there. It may answer (briefly); chatter between
        // other people it passes on.
        let open = batch.iter().any(|h| !h.to_others);
        let alone = open && self.only_agent_in(&agent, room).await;
        let to_room = batch
            .iter()
            .any(|h| !h.to_others && (alone || to_the_room(&h.words)));
        let Some(ear) = self.ears.get(key) else {
            return;
        };
        let context = ear.context(&first.id);
        let said = if to_room {
            "to whoever is listening"
        } else {
            "not addressed to you"
        };
        let mut text = if batch.len() == 1 {
            format!(
                "{}\n\n({} said this in #{room_name}, {said}.)",
                first.words, first.by
            )
        } else {
            let mut t = format!("New messages in #{room_name}, {said}:");
            if skipped > 0 {
                t.push_str(&format!("\n({skipped} earlier messages skipped)"));
            }
            for h in &batch {
                t.push_str(&format!("\n{}: {}", h.by, h.words));
            }
            t
        };
        if !context.is_empty() {
            text.push_str(&format!(
                "\n\nEarlier in #{room_name}, oldest first:\n{}",
                context.join("\n")
            ));
        }
        let pass = format!(
            "pass: call the cortadis `pass` tool with room \"{room}\" (or reply with exactly {PASS}). A pass posts nothing."
        );
        if to_room {
            let only = if alone {
                format!(" You are the only agent in #{room_name}.")
            } else {
                String::new()
            };
            text.push_str(&format!(
                "\n\nThis reads as said to whoever is listening in #{room_name}, so you may answer.{only} Keep it brief; your reply is posted in the room when this turn ends. If it is plainly meant for someone else, {pass}"
            ));
        } else {
            text.push_str(&format!(
                "\n\nYou are in #{room_name}, but nobody asked you. Reply only if you have something useful to add; your reply is posted in the room when this turn ends. Otherwise {pass}"
            ));
        }
        let item = format!("heard:{}", last.id);
        self.items.insert(
            item.clone(),
            Item {
                local: local.clone(),
                agent,
                room: room.clone(),
                request: None,
                title: truncate(&last.words, 80),
                quiet: true,
            },
        );
        let (local, room) = (local.clone(), room.clone());
        self.prompt(&local, text, Some(origin), item, &room, &by)
            .await;
    }

    /// Whether `agent` is the only agent member of `room`, as the server
    /// lists them. False when that cannot be told.
    async fn only_agent_in(&self, agent: &str, room: &str) -> bool {
        let Some(token) = self.token_of(agent) else {
            return false;
        };
        match self
            .http("GET", &format!("/rooms/{room}/members"), &token, None)
            .await
        {
            Ok(v) => {
                let members = crate::remote::items(&v, "members");
                !members.is_empty()
                    && members
                        .iter()
                        .filter(|m| {
                            str_of(m, "kind") == "agent"
                                || str_of(m, "principal_id").starts_with("ag_")
                        })
                        .all(|m| str_of(m, "principal_id") == agent)
            }
            Err(e) => {
                log::debug!("cortadis link: members of {room}: {e}");
                false
            }
        }
    }

    /// Someone answered a card in the room (approve, deny, vote, or a reply):
    /// settle the decision. The server lets only the owner or a moderator
    /// decide an approval; votes and replies count from the owner only.
    async fn on_card_answer(&mut self, card_id: &str, m: &Value, origin: Option<Origin>) {
        let Some(card) = self.cards.get(card_id) else {
            return;
        };
        let kind = str_of(m, "type");
        let action = m
            .pointer("/body/action")
            .and_then(Value::as_str)
            .unwrap_or("");
        let reply = m
            .pointer("/body/text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        if action != "approve" && action != "deny" && origin != Some(Origin::Owner) {
            return;
        }
        let pending = self
            .d
            .decisions
            .list(Some(&card.local))
            .into_iter()
            .find(|x| x.id == card.decision);
        let by = str_of(m, "from_handle").to_string();
        let room_name = self
            .state
            .agents
            .get(&card.local)
            .and_then(|l| l.names.get(&card.room).cloned())
            .unwrap_or_else(|| card.room.clone());
        let (agent, room, dkind) = (card.agent.clone(), card.room.clone(), card.kind);
        let decision_id = card.decision.clone();
        let (option, text) = match (kind, action) {
            ("action", "approve" | "deny") => match dkind {
                DecisionKind::Plan => (
                    Some(
                        if action == "approve" {
                            plan::YES
                        } else {
                            plan::NO
                        }
                        .to_string(),
                    ),
                    None,
                ),
                _ => (
                    pending.as_ref().and_then(|p| pick(p, action == "approve")),
                    None,
                ),
            },
            ("action", "vote") if dkind == DecisionKind::Question => {
                let option = str_of(&m["body"], "option_id");
                if pending
                    .as_ref()
                    .is_some_and(|p| !p.options.iter().any(|o| o.id == option))
                {
                    return;
                }
                (Some(option.to_string()), None)
            }
            ("text", _) if reply.is_some() => match (dkind, &pending, reply) {
                (DecisionKind::Plan, _, reply) => (Some(plan::CHANGES.to_string()), reply),
                (DecisionKind::Question, Some(p), Some(r)) if !p.allow_text => {
                    let Some(o) = named_option(p, &r) else {
                        let ids: Vec<&str> = p.options.iter().map(|o| o.id.as_str()).collect();
                        let msg = format!(
                            "{decision_id} takes one of its options: {}.",
                            ids.join(", ")
                        );
                        self.post_text(&agent, &room, &msg, None).await;
                        return;
                    };
                    (Some(o), None)
                }
                (DecisionKind::Question, Some(p), Some(r)) if !pollable(p) => {
                    match named_option(p, &r) {
                        Some(o) => (Some(o), None),
                        None => (None, Some(r)),
                    }
                }
                (DecisionKind::Question, _, reply) => (None, reply),
                _ => return,
            },
            _ => return,
        };
        let answer = DecisionAnswer {
            option,
            text,
            by: if by.is_empty() { "room".into() } else { by },
            via: format!("room:#{room_name}"),
            at: now_unix(),
        };
        // Settled already (here, elsewhere, or timed out): the room hears by
        // whom and from where.
        if let Err(e) = decisions::resolve(&self.d, &decision_id, answer) {
            self.post_text(&agent, &room, &e.message, None).await;
        }
    }

    // Daemon events.

    async fn on_event(&mut self, ws: &mut Option<Ws>, e: Event) {
        match e {
            Event::AgentCreated { agent } | Event::AgentUpdated { agent } => {
                let name = agent.spec.name.clone();
                // Renamed: the link's record follows the Cortadis agent.
                if let Some(c) = &agent.cortadis {
                    let l = self.linked_as(&name, c);
                    if let Some(local) = self.attached.get_mut(&l.id) {
                        *local = name.clone();
                    }
                }
                let linked = self.state.agents.get(&name).map(|l| l.id.clone());
                let attached = linked
                    .as_ref()
                    .is_some_and(|id| self.attached.contains_key(id));
                if agent.machine != self.d.machine {
                    // Moved to another machine: its daemon acts for it now.
                    if let Some(id) = linked.filter(|_| attached) {
                        self.attached.remove(&id);
                        self.send(ws, json!({"op": "detach", "agent": id})).await;
                    }
                    return;
                }
                if ws.is_none() {
                    return;
                }
                if !attached {
                    if !self.elsewhere.contains_key(&name)
                        && !self.pending.contains(&name)
                        && let Err(e) = self.attach(ws, &agent).await
                    {
                        log::warn!("cortadis link: agent {name}: {e}");
                    }
                    return;
                }
                // New rooms: subscribe to them.
                let known = self
                    .state
                    .agents
                    .get(&name)
                    .map(|l| l.names.values().cloned().collect::<Vec<_>>())
                    .unwrap_or_default();
                if agent
                    .spec
                    .rooms
                    .iter()
                    .any(|r| !known.iter().any(|k| k == r.trim_start_matches('#')))
                {
                    self.subscribe_all(ws, &name).await;
                }
            }
            Event::AgentRemoved { name } => {
                self.pending.remove(&name);
                self.elsewhere.remove(&name);
                if let Some(l) = self.state.agents.remove(&name) {
                    if self.attached.remove(&l.id).is_some() {
                        self.send(ws, json!({"op": "detach", "agent": l.id})).await;
                    }
                    self.save();
                }
            }
            Event::SessionOutput {
                name,
                stream,
                line,
                partial: false,
                ..
            } => match stream {
                OutputStream::Agent => self.replies.entry(name).or_default().push(line),
                OutputStream::Tool => {
                    // Text before a tool call is narration; the reply is what follows.
                    self.replies.remove(&name);
                    self.progress(ws, &name, &line).await
                }
                // Exactly the proxy's line: the link's own "-- passed in ..."
                // must not count as a pass for the next turn.
                OutputStream::Daemon if is_pass_line(&line) => {
                    self.passed.insert(name);
                }
                // The turn goes on with a revised plan; its reply is the one.
                OutputStream::Daemon if line == crate::ask::REVISING => {
                    self.replies.remove(&name);
                    self.passed.remove(&name);
                }
                _ => {}
            },
            Event::SessionTurnEnded {
                name,
                stop_reason,
                item,
                ..
            } => {
                let reply = reply_text(&self.replies.remove(&name).unwrap_or_default());
                let pass = if self.passed.remove(&name) {
                    Some("the pass tool")
                } else if reply
                    .lines()
                    .last()
                    .is_some_and(|l| l.trim().trim_end_matches('.').eq_ignore_ascii_case(PASS))
                {
                    Some("a reply of PASS")
                } else {
                    None
                };
                match item {
                    Some(i) => match self.items.remove(&i) {
                        Some(it) => self.done(it, &stop_reason, &reply, pass).await,
                        None => self.note(
                            &name,
                            log::Level::Info,
                            &format!(
                                "turn for {i} ended ({stop_reason}); not room work the link knows, nothing posted"
                            ),
                        ),
                    },
                    None => log::debug!(
                        "cortadis link: {name}: local turn ended ({stop_reason}), nothing posted"
                    ),
                }
                self.release(&name);
            }
            // A new or ended session starts from nothing: no reply lines or
            // pass left over from a turn that never ended.
            Event::SessionStarted { name, .. } => {
                self.replies.remove(&name);
                self.passed.remove(&name);
            }
            Event::SessionExited { name, .. } => {
                self.replies.remove(&name);
                self.passed.remove(&name);
                self.release(&name);
            }
            Event::DecisionRequested { decision } => {
                if decision.kind == DecisionKind::Trust
                    && let Some(room) = &decision.context.room
                {
                    let by = decision.context.requested_by.clone().unwrap_or_default();
                    self.approvals
                        .insert(decision.id.clone(), (room.clone(), by));
                }
                self.card(decision).await
            }
            Event::DecisionResolved { id, agent, answer } => {
                if let Some((room, by)) = self.approvals.remove(&id)
                    && answer.option.as_deref() != Some(crate::trust::ALLOW)
                {
                    let why = format!("trust refused ({id} not allowed)");
                    self.dropped(&agent, &room, &by, &why);
                }
                if let Some(card_id) = self.card_of.remove(&id) {
                    self.settled.push_back(card_id.clone());
                    while self.settled.len() > KEEP_SETTLED_CARDS {
                        if let Some(old) = self.settled.pop_front() {
                            self.cards.remove(&old);
                        }
                    }
                    if let Some(card) = self.cards.get(&card_id)
                        && !answer.via.starts_with("room:")
                    {
                        let (agent, room) = (card.agent.clone(), card.room.clone());
                        let what = match (&answer.option, &answer.text) {
                            (Some(o), Some(t)) => format!("{o} ({t:?})"),
                            (Some(o), None) => o.clone(),
                            (None, Some(t)) => format!("{t:?}"),
                            (None, None) => "cancelled".into(),
                        };
                        let msg = format!("Decided via {} by {}: {what}.", answer.via, answer.by);
                        self.post_text(&agent, &room, &msg, None).await;
                    }
                }
            }
            _ => {}
        }
    }

    /// The agent's working status in the room of the work it is on.
    async fn progress(&mut self, ws: &mut Option<Ws>, local: &str, line: &str) {
        let Some(it) = self.items.values().find(|i| i.local == local && !i.quiet) else {
            return;
        };
        let (agent, room) = (it.agent.clone(), it.room.clone());
        let now = Instant::now();
        if self
            .typed
            .get(local)
            .is_some_and(|t| now.duration_since(*t) < TYPING_EVERY)
        {
            return;
        }
        self.typed.insert(local.to_string(), now);
        self.send_as(
            ws,
            &agent,
            json!({"op": "typing", "room": room, "text": truncate(line, MAX_STATUS)}),
        )
        .await;
    }

    /// A decision during room work becomes a card there: an approval block
    /// for a permission or plan, a poll for a question with options, a text
    /// for a free-text question.
    async fn card(&mut self, decision: Decision) {
        let Some(item) = decision.context.extra.get("item").and_then(Value::as_str) else {
            return;
        };
        let Some(it) = self.items.get(item) else {
            return;
        };
        let (agent, room, local) = (it.agent.clone(), it.room.clone(), it.local.clone());
        let at = format!("({local} on {})", self.machine_name);
        let body = match decision.kind {
            DecisionKind::Plan => json!({
                "block": "approval",
                "command": truncate(decision.context.detail.as_deref().unwrap_or(""), MAX_REPLY),
                "body": format!(
                    "{} Approve to go ahead, deny to keep planning, or reply to this card with what to change. {at}",
                    decision.prompt
                ),
            }),
            DecisionKind::Question => question_card(&decision, &at),
            _ => {
                let workdir = self
                    .d
                    .agents
                    .info(&local)
                    .map(|i| i.session.map_or(i.spec.dir, |s| s.workdir))
                    .unwrap_or_default();
                let home = std::env::var("HOME").unwrap_or_default();
                approval_card(&decision, &local, &self.machine_name, &workdir, &home)
            }
        };
        let ty = if body.get("block").is_some() {
            "block"
        } else {
            "text"
        };
        let draft = json!({
            "type": ty,
            "body": body,
            "client_id": format!("decision:{}", decision.id),
        });
        match self.post(&agent, &room, draft).await {
            Ok(id) => {
                self.card_of.insert(decision.id.clone(), id.clone());
                self.cards.insert(
                    id,
                    Card {
                        decision: decision.id,
                        kind: decision.kind,
                        local,
                        agent,
                        room,
                    },
                );
            }
            Err(e) => log::warn!("cortadis link: posting a decision card: {e}"),
        }
    }

    /// The turn for a piece of room work ended: report it, without the
    /// transcript. `pass` says how the agent passed, if it did.
    async fn done(&mut self, it: Item, stop_reason: &str, reply: &str, pass: Option<&str>) {
        let room_name = self
            .state
            .agents
            .get(&it.local)
            .and_then(|l| l.names.get(&it.room).cloned())
            .unwrap_or_else(|| it.room.clone());
        // Redacted before the cut, which could leave half a secret.
        let what = it.request.as_deref().map_or_else(
            || one_line(&truncate(&self.d.redact.apply(&it.title), 60)),
            |r| format!("request {r}"),
        );
        if let Some(how) = pass
            && it.request.is_none()
        {
            // Not interested: nothing in the room, a line in the transcript.
            log::info!(
                "cortadis link: {}: passed on \"{what}\" in #{room_name} ({how}); nothing posted",
                it.local
            );
            let session = self
                .d
                .agents
                .info(&it.local)
                .ok()
                .and_then(|i| i.session.map(|s| s.id));
            crate::agents::session_log(
                &self.d,
                &it.local,
                session,
                OutputStream::Daemon,
                &format!("-- passed in #{room_name}: nothing posted"),
            );
            return;
        }
        let Some(token) = self.token_of(&it.agent) else {
            self.note(
                &it.local,
                log::Level::Warn,
                &format!(
                    "turn on \"{what}\" ended but the agent has no token; nothing posted in #{room_name}"
                ),
            );
            return;
        };
        let handle = self
            .state
            .agents
            .get(&it.local)
            .map(|l| l.handle.clone())
            .unwrap_or_default();
        let owner = handle.split('/').next().unwrap_or("the owner").to_string();
        let session = format!(
            "Session: lives on {owner}'s machine ({}).",
            self.machine_name
        );
        let summary = cut_reply(reply, MAX_REPLY);
        let finished = stop_reason == "end_turn";
        let posted = if let Some(req) = &it.request {
            if finished {
                let note = if summary.is_empty() {
                    session.clone()
                } else {
                    format!("{summary}\n{session}")
                };
                if let Err(e) = self
                    .http(
                        "POST",
                        &format!("/requests/{req}"),
                        &token,
                        Some(json!({"status": "done", "note": truncate(&note, 1000)})),
                    )
                    .await
                {
                    log::warn!("cortadis link: finishing {req}: {e}");
                }
                let text = format!("Done: {}\n{summary}\n{session}", it.title);
                self.post_text(
                    &it.agent,
                    &it.room,
                    text.trim(),
                    Some(format!("done:{req}")),
                )
                .await
            } else {
                let text = format!("Stopped ({stop_reason}): {}\n{session}", it.title);
                self.post_text(&it.agent, &it.room, &text, None).await
            }
        } else if summary.is_empty() {
            self.note(
                &it.local,
                log::Level::Info,
                &format!(
                    "turn on \"{what}\" ended ({stop_reason}) with no reply text; nothing posted in #{room_name}"
                ),
            );
            return;
        } else {
            self.post_text(&it.agent, &it.room, &summary, None).await
        };
        let outcome = match posted {
            Some(id) => format!(
                "posted {id} in #{room_name} ({} characters)",
                summary.chars().count()
            ),
            None => format!("posting in #{room_name} failed"),
        };
        self.note(
            &it.local,
            log::Level::Info,
            &format!("turn on \"{what}\" ended ({stop_reason}); {outcome}"),
        );
    }

    /// Post a text message as the agent; its ID, or None (logged) if it failed.
    async fn post_text(
        &self,
        agent: &str,
        room: &str,
        text: &str,
        client_id: Option<String>,
    ) -> Option<String> {
        let mut draft = json!({"type": "text", "body": {"text": text}});
        if let Some(c) = client_id {
            draft["client_id"] = json!(c);
        }
        match self.post(agent, room, draft).await {
            Ok(id) => Some(id),
            Err(e) => {
                log::warn!("cortadis link: posting to {room}: {e}");
                None
            }
        }
    }

    /// Post a message as the agent; returns its ID.
    async fn post(&self, agent: &str, room: &str, draft: Value) -> Result<String, String> {
        let token = self.token_of(agent).ok_or("no token for the agent")?;
        let v = self
            .http(
                "POST",
                &format!("/rooms/{room}/messages"),
                &token,
                Some(draft),
            )
            .await?;
        Ok(str_of(&v, "id").to_string())
    }
}

/// The reply as the agent wrote it: its lines joined with newlines, byte for
/// byte, without the blank lines around it. Leading spaces stay (an indented
/// first line may be code).
pub fn reply_text(lines: &[String]) -> String {
    let blank = |l: &&String| l.trim().is_empty();
    let start = lines.iter().position(|l| !blank(&l)).unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(|l| !blank(&l))
        .map_or(start, |i| i + 1);
    lines[start..end.max(start)].join("\n")
}

/// `reply`, cut at a line boundary to at most about `max` characters, with an
/// open code fence closed so the cut does not swallow the room's markup.
pub fn cut_reply(reply: &str, max: usize) -> String {
    if reply.chars().count() <= max {
        return reply.to_string();
    }
    let mut out = String::new();
    let mut fence: Option<String> = None;
    for line in reply.split('\n') {
        if out.chars().count() + line.chars().count() + 1 > max.saturating_sub(8) {
            break;
        }
        let t = line.trim_start();
        let ticks = match t.chars().next() {
            Some(c @ ('`' | '~')) => t.len() - t.trim_start_matches(c).len(),
            _ => 0,
        };
        if ticks >= 3 {
            let mark = &t[..ticks];
            match &fence {
                Some(open) if mark.starts_with(open.as_str()) && t[ticks..].trim().is_empty() => {
                    fence = None
                }
                None => fence = Some(mark.to_string()),
                _ => {}
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    if out.is_empty() {
        // One huge line: cut it.
        return truncate(reply, max);
    }
    if let Some(open) = fence {
        out.push_str(&open);
        out.push('\n');
    }
    out.push_str("...");
    out
}

/// The names an agent goes by in a room's words: its name, its handle (and
/// the handle's last part) and its harness, by name and display name.
pub fn names_of(info: &AgentInfo, handle: &str) -> Vec<String> {
    let mut v = vec![info.spec.name.clone(), info.spec.harness.clone()];
    if let Some(k) = crate::harness::builtin(&info.spec.harness) {
        v.push(k.display.to_string());
    }
    if !handle.is_empty() {
        v.push(handle.rsplit('/').next().unwrap_or(handle).to_string());
    }
    v
}

fn words_of(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// One of `names` appears in `text` as whole words, case and punctuation
/// aside ("claude-code" and "Claude Code" both match "Claude Code, hi").
/// Names shorter than three letters never match.
pub fn names_it(text: &str, names: &[String]) -> bool {
    let words = words_of(text);
    names.iter().any(|n| {
        let name = words_of(n);
        name.iter().map(String::len).sum::<usize>() >= 3
            && words.windows(name.len()).any(|w| w == name.as_slice())
    })
}

/// Words that read as said to the whole room: a greeting, a call to
/// everyone, or a question.
pub fn to_the_room(text: &str) -> bool {
    const OPENERS: &[&str] = &[
        "hi",
        "hello",
        "hey",
        "heya",
        "hiya",
        "yo",
        "howdy",
        "greetings",
        "morning",
        "anyone",
        "anybody",
        "everyone",
        "everybody",
        "somebody",
        "someone",
        "all",
        "folks",
        "team",
    ];
    let words = words_of(text);
    let opener = match words.as_slice() {
        [a, b, ..] if a == "good" => matches!(b.as_str(), "morning" | "afternoon" | "evening"),
        [a, b, ..] if a == "y" && b == "all" => true,
        [a, ..] => OPENERS.contains(&a.as_str()),
        [] => false,
    };
    opener || text.contains('?')
}

/// A running session, the only kind heard messages reach.
fn running(info: &AgentInfo) -> bool {
    info.state == cortadis_daemon_protocol::agent::AgentState::Running
}

/// The line [`note_pass`] writes (`-- pass: ...`), and nothing else: the
/// link's own `-- passed in #room: nothing posted` shares the prefix.
pub fn is_pass_line(line: &str) -> bool {
    line.strip_prefix(PASS_LINE)
        .is_some_and(|rest| rest.starts_with(':'))
}

/// The MCP proxy saw the agent call Cortadis `pass`: note it in the session,
/// where the link (and the transcript) see it. The turn then posts nothing.
pub fn note_pass(d: &Daemon, local: &str, room: &str) {
    let session = d
        .agents
        .info(local)
        .ok()
        .and_then(|i| i.session.map(|s| s.id));
    let room = if room.is_empty() { "a room" } else { room };
    crate::agents::session_log(
        d,
        local,
        session,
        OutputStream::Daemon,
        &format!("{PASS_LINE}: {local} passed in {room}"),
    );
}

/// A permission's card: the full command, a short line saying what it does
/// and where, and structured fields for clients that read them directly.
fn approval_card(d: &Decision, agent: &str, machine: &str, workdir: &str, home: &str) -> Value {
    let action = action_of(d, workdir, home);
    let command = d.context.detail.as_deref().unwrap_or(&d.prompt);
    json!({
        "block": "approval",
        "command": truncate(command, 1000),
        "body": format!("{action} on {machine}"),
        "action": action,
        "kind": kind_of(d),
        "agent": agent,
        "machine": machine,
        "cwd": show_workdir(workdir, home),
    })
}

fn kind_of(d: &Decision) -> &'static str {
    match str_of(&d.context.extra, "tool_kind") {
        "execute" => "execute",
        "edit" | "delete" | "move" => "edit",
        "fetch" => "fetch",
        _ => "other",
    }
}

fn show_workdir(workdir: &str, home: &str) -> String {
    if workdir.is_empty() {
        return String::new();
    }
    if home.is_empty() {
        return workdir.to_string();
    }
    match std::path::Path::new(workdir).strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => workdir.to_string(),
    }
}

const MAX_ACTION: usize = 60;

/// What a permission would do, in a few words: from the tool kind, else
/// from the harness's title.
fn action_of(d: &Decision, workdir: &str, home: &str) -> String {
    let extra = &d.context.extra;
    let call = &extra["acp_tool_call"];
    let verb = match str_of(extra, "tool_kind") {
        "execute" => return "Run a command".into(),
        "fetch" => return "Fetch a web page".into(),
        "edit" => "Edit",
        "read" => "Read",
        "delete" => "Delete",
        "move" => "Move",
        _ => "",
    };
    let paths = paths_of(call);
    if !verb.is_empty()
        && let Some(first) = paths.first()
    {
        let path = short_path(first, workdir, home);
        let more = paths.len() - 1;
        // A move's second location is where the first one goes.
        return if more == 0 || verb == "Move" {
            format!("{verb} {path}")
        } else {
            format!("{verb} {path} and {more} more")
        };
    }
    let title = collapse_ws(str_of(call, "title"));
    let title = title.trim_end_matches(['?', '.', ' ']);
    if title.is_empty() {
        return "Run a tool".into();
    }
    truncate(title, MAX_ACTION)
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The files an ACP tool call touches: its locations, else its diffs, else
/// the path in its input.
fn paths_of(call: &Value) -> Vec<String> {
    let listed = |key: &str, diff: bool| {
        let mut out: Vec<String> = Vec::new();
        for c in call[key].as_array().into_iter().flatten() {
            let p = collapse_ws(str_of(c, "path"));
            if (!diff || c["type"] == "diff") && !p.is_empty() && !out.contains(&p) {
                out.push(p);
            }
        }
        out
    };
    let mut paths = listed("locations", false);
    if paths.is_empty() {
        paths = listed("content", true);
    }
    if paths.is_empty() {
        paths.extend(
            ["file_path", "notebook_path", "filePath", "path"]
                .iter()
                .map(|k| collapse_ws(str_of(&call["rawInput"], k)))
                .find(|p| !p.is_empty()),
        );
    }
    paths
}

/// `path` relative to the workdir, or with `~` for home; a long one keeps
/// its end.
fn short_path(path: &str, workdir: &str, home: &str) -> String {
    let under = |base: &str| {
        if base.is_empty() {
            return None;
        }
        let rest = std::path::Path::new(path).strip_prefix(base).ok()?;
        Some(rest.display().to_string())
    };
    let shown = match under(workdir) {
        Some(rest) if !rest.is_empty() => rest,
        _ => match under(home) {
            Some(rest) if rest.is_empty() => "~".into(),
            Some(rest) => format!("~/{rest}"),
            None => path.to_string(),
        },
    };
    let n = shown.chars().count();
    if n <= MAX_ACTION {
        return shown;
    }
    let tail: String = shown.chars().skip(n - (MAX_ACTION - 3)).collect();
    format!("...{tail}")
}

/// The harness option for a room answer: allow_once first, then any allow;
/// reject_once first, then any reject.
/// What a poll block holds: characters per text, and how many options.
const POLL_TEXT: usize = 200;
const POLL_OPTIONS: std::ops::RangeInclusive<usize> = 2..=20;

fn pollable(d: &Decision) -> bool {
    POLL_OPTIONS.contains(&d.options.len())
}

/// The option a reply names, by id or label.
fn named_option(d: &Decision, reply: &str) -> Option<String> {
    let r = reply.trim().trim_end_matches('.').to_lowercase();
    d.options
        .iter()
        .find(|o| o.id.to_lowercase() == r || o.label.trim().to_lowercase() == r)
        .map(|o| o.id.clone())
}

/// A question's card body: a poll, or a text listing the options when a
/// poll cannot hold them.
fn question_card(d: &Decision, at: &str) -> Value {
    let label = |o: &cortadis_daemon_protocol::decision::DecisionOption| {
        let l = if o.label.trim().is_empty() {
            &o.id
        } else {
            &o.label
        };
        if d.recommended.as_deref() == Some(o.id.as_str())
            && !l.to_ascii_lowercase().contains("recommended")
        {
            format!("{l} (recommended)")
        } else {
            l.clone()
        }
    };
    if pollable(d) {
        let hint = if d.allow_text {
            " (or reply in your own words)"
        } else {
            ""
        };
        let q = truncate(&d.prompt, POLL_TEXT - hint.len());
        return json!({
            "block": "poll",
            "question": format!("{q}{hint}"),
            "options": d.options.iter().map(|o| {
                json!({"id": o.id, "label": truncate(&label(o), POLL_TEXT)})
            }).collect::<Vec<_>>(),
        });
    }
    if d.options.is_empty() {
        return json!({"text": format!("{} Reply to this message to answer. {at}", d.prompt)});
    }
    let list: Vec<String> = d
        .options
        .iter()
        .map(|o| format!("{}: {}", o.id, label(o)))
        .collect();
    let how = if d.allow_text {
        "an option or your own words"
    } else {
        "an option"
    };
    json!({"text": format!(
        "{}\n{}\nReply to this message with {how}. {at}",
        d.prompt,
        list.join("\n")
    )})
}

fn pick(d: &Decision, approve: bool) -> Option<String> {
    let kinds: &[&str] = if approve {
        &["allow_once", "allow_always"]
    } else {
        &["reject_once", "reject_always"]
    };
    let prefix = if approve { "allow" } else { "reject" };
    kinds
        .iter()
        .find_map(|k| {
            d.options
                .iter()
                .find(|o| o.description.as_deref() == Some(k))
        })
        .or_else(|| d.options.iter().find(|o| o.id.starts_with(prefix)))
        .map(|o| o.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn question_cards_fit_the_message_format() {
        let mut d: Decision = serde_json::from_value(json!({
            "id": "dec-1", "agent": "a", "kind": "question", "asked_at": 0,
            "prompt": "why ".repeat(100), "allow_text": true, "recommended": "2",
        }))
        .unwrap();
        for n in [0, 1, 2, 20, 21] {
            d.options = (1..=n)
                .map(|i| cortadis_daemon_protocol::decision::DecisionOption {
                    id: i.to_string(),
                    label: if i == 1 {
                        String::new()
                    } else {
                        "x".repeat(300)
                    },
                    description: None,
                })
                .collect();
            let body = question_card(&d, "(a on m)");
            let poll = body.get("block").is_some();
            assert_eq!(poll, (2..=20).contains(&n));
            if poll {
                assert!(str_of(&body, "question").ends_with("(or reply in your own words)"));
            }
            let ty = if poll { "block" } else { "text" };
            let draft: rtp::MessageDraft =
                serde_json::from_value(json!({"type": ty, "body": body})).unwrap();
            draft.validate().unwrap();
        }
        assert_eq!(named_option(&d, "3.").as_deref(), Some("3"));
        assert_eq!(named_option(&d, "other"), None);
    }

    #[test]
    fn approval_cards_say_the_action_briefly() {
        let body = |kind: Value, call: Value| {
            let d: Decision = serde_json::from_value(json!({
                "id": "dec-1", "agent": "a", "kind": "permission", "asked_at": 0,
                "prompt": "Allow it?",
                "context": {"detail": "rm -rf build", "extra": {"tool_kind": kind, "acp_tool_call": call}},
            }))
            .unwrap();
            let card = approval_card(&d, "a", "m", "/h/ada/w", "/h/ada");
            assert_eq!(card["command"], "rm -rf build");
            assert_eq!(card["agent"], "a");
            assert_eq!(card["machine"], "m");
            assert_eq!(card["cwd"], "~/w");
            let action = card["action"].as_str().unwrap();
            assert_eq!(card["body"], format!("{action} on m"));
            let draft: rtp::MessageDraft =
                serde_json::from_value(json!({"type": "block", "body": card})).unwrap();
            draft.validate().unwrap();
            (
                str_of(&card, "body").to_string(),
                card["kind"].as_str().unwrap().to_string(),
            )
        };
        let at = |p: &str| json!({"locations": [{"path": p}]});
        let (line, kind) = body(json!("execute"), json!({}));
        assert_eq!(
            (line.as_str(), kind.as_str()),
            ("Run a command on m", "execute")
        );
        let (line, kind) = body(json!("fetch"), json!({}));
        assert_eq!(
            (line.as_str(), kind.as_str()),
            ("Fetch a web page on m", "fetch")
        );
        let (line, kind) = body(json!("edit"), at("/h/ada/w/src/a.rs"));
        assert_eq!(
            (line.as_str(), kind.as_str()),
            ("Edit src/a.rs on m", "edit")
        );
        assert_eq!(body(json!("read"), at("/h/ada/.rc")).0, "Read ~/.rc on m");
        assert_eq!(
            body(json!("read"), at("/h/adam/x")).0,
            "Read /h/adam/x on m"
        );
        assert_eq!(body(json!("read"), at("/h/ada/.rc")).1, "other");
        let (line, kind) = body(
            json!("delete"),
            json!({"content": [{"type": "diff", "path": "/etc/x"}]}),
        );
        assert_eq!(
            (line.as_str(), kind.as_str()),
            ("Delete /etc/x on m", "edit")
        );
        let (line, kind) = body(json!("move"), json!({"rawInput": {"file_path": "a"}}));
        assert_eq!((line.as_str(), kind.as_str()), ("Move a on m", "edit"));
        assert_eq!(
            body(
                json!("edit"),
                json!({"locations": [{"path": "a"}, {"path": "b"}]})
            )
            .0,
            "Edit a and 1 more on m"
        );
        let long = body(json!("edit"), at(&format!("/{}/a.rs", "d".repeat(100)))).0;
        assert!(long.starts_with("Edit ...") && long.ends_with("/a.rs on m"));

        let titled = |t: &str| json!({"title": t});
        assert_eq!(
            body(json!("other"), titled("Use\nLinear?")).0,
            "Use Linear on m"
        );
        assert_eq!(
            body(json!("edit"), titled("Edit files")).0,
            "Edit files on m"
        );
        assert_eq!(body(Value::Null, json!({})).0, "Run a tool on m");
        let long = body(json!("search"), titled(&"x".repeat(200))).0;
        assert_eq!(long.chars().count(), MAX_ACTION + " on m".len());
    }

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

    #[test]
    fn answers_pick_the_harness_options() {
        use cortadis_daemon_protocol::decision::{DecisionContext, DecisionKind, DecisionOption};
        let opt = |id: &str, kind: &str| DecisionOption {
            id: id.into(),
            label: id.into(),
            description: Some(kind.into()),
        };
        let d = Decision {
            id: "dec-1".into(),
            agent: "a".into(),
            session: None,
            kind: DecisionKind::Permission,
            prompt: "Allow?".into(),
            options: vec![
                opt("always", "allow_always"),
                opt("once", "allow_once"),
                opt("no", "reject_once"),
            ],
            recommended: None,
            allow_text: false,
            context: DecisionContext::default(),
            asked_at: 0,
            deadline: None,
        };
        assert_eq!(pick(&d, true).as_deref(), Some("once"));
        assert_eq!(pick(&d, false).as_deref(), Some("no"));
    }

    #[test]
    fn names_and_open_words() {
        let names: Vec<String> = ["claude-code", "Claude Code", "rev"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(names_it("Claude Code, can you hear me", &names));
        assert!(names_it("ask claude-code about it", &names));
        assert!(names_it("@rev: thoughts", &names));
        assert!(!names_it("I asked Claude yesterday", &names));
        assert!(!names_it("reviewing the code", &names));
        assert!(!names_it("pi is 3.14", &["pi".to_string()]));
        assert!(to_the_room("Hello, can you hear me?"));
        assert!(to_the_room("hey"));
        assert!(to_the_room("Good morning all"));
        assert!(to_the_room("y'all see this"));
        assert!(to_the_room("is CI red?"));
        assert!(to_the_room("anyone around"));
        assert!(!to_the_room("pushed the fix"));
        assert!(!to_the_room("this is a hint"));
    }

    #[test]
    fn replies_keep_their_lines_and_cuts_close_fences() {
        let lines = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            reply_text(&lines(&["", "  ", "```", "  a *b*", "", "```", ""])),
            "```\n  a *b*\n\n```"
        );
        assert_eq!(reply_text(&lines(&["", " "])), "");
        let short = "```\nx\n```";
        assert_eq!(cut_reply(short, 100), short);
        let long = format!("intro\n````md\n{}", "  line *x*\n".repeat(50));
        let cut = cut_reply(&long, 120);
        assert!(cut.chars().count() <= 120, "{cut}");
        assert!(cut.starts_with("intro\n````md\n  line *x*\n"), "{cut}");
        assert!(cut.ends_with("\n````\n..."), "{cut}");
        let closed = format!("```\nx\n```\n{}", "word ".repeat(40));
        assert_eq!(cut_reply(&closed, 50), "```\nx\n```\n...");
    }
}
