//! Session transcripts (cortadis-com/daemon#11).
//!
//! Every session gets an append-only transcript of structured records
//! (start, prompts with their origin, output lines per stream, tool calls,
//! decisions and answers, turn ends with usage, end) under
//! `transcripts/<agent>/<id>.tr`, where `<id>` is `<start unix secs>-<session>`.
//!
//! Encryption at rest: one random 32-byte data key per machine lives in the
//! OS keychain (`transcripts/key`, see [`crate::secrets`]). Each agent has
//! its own random key, stored in `transcripts/<agent>/key` sealed with the
//! machine key. Every record is sealed on its own with XChaCha20-Poly1305
//! (random 24-byte nonce; the transcript id and the record's position are
//! the associated data, so records cannot be moved between files or
//! reordered). Deleting an agent deletes its folder and with it its key, so
//! copies of its records left anywhere stay unreadable; a wipe also deletes
//! the machine key.
//!
//! A small plaintext `<id>.meta` next to each transcript holds only numbers
//! and the harness name (times, turns, record count, synced), so listing
//! needs no decryption.
//!
//! Redaction: harness tokens and secret `env` values (the spec's
//! `secret_env`, plus keys that look like credentials) are replaced with
//! `[redacted]` in every string of a record before it is sealed.
//!
//! Retention: the agent's `transcript_keep_days` and `transcript_max_mb`,
//! enforced when a session ends, when the daemon starts, and by one timer
//! set for the next expiry. No polling.
//!
//! One history: `agent.logs`, `cortadis logs` / `logs -f`, attach replay
//! and the dashboard all read this store. Every published session-log line
//! is an [`Entry::Output`] record (in the open session transcript, or in
//! `history.tr` between sessions). ACP `session/update` payloads used for
//! `agent.attach` replay are stored as `type: acp` frames in the same
//! session file and omitted from `transcript.get` / export so the public
//! record list stays the same shape. `history.tr` rotates at
//! `agent_log_max_bytes` into `history.tr.1`. Follow stays event-driven
//! (`SessionOutput` / `AcpUpdate`); nothing here polls.
//!
//! Older daemons kept a plaintext `logs/agents/<name>.log` and later an
//! encrypted `session.log`. [`boot`] copies those lines into `history.tr`
//! once and leaves the old files on disk so they stay readable.
//!
//! Sync: off unless the agent's `sync` is `on`. Then a finished session's
//! records go to a [`SyncSink`] (see there for the server side).
//!
//! Recording follows daemon events ([`observe`], called from
//! [`Daemon::emit`]); only prompts (for their origin) and tool calls (for
//! their fields) are recorded by direct calls. Nothing here takes the
//! agents lock, since events are emitted while it is held.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use cortadis_daemon_protocol::agent::{AgentSpec, Origin, SyncMode};
use cortadis_daemon_protocol::base64;
use cortadis_daemon_protocol::events::{Event, OutputStream};
use cortadis_daemon_protocol::rpc::{RpcError, codes};
use cortadis_daemon_protocol::transcript::{
    Entry, ExportFormat, Record, TranscriptExportParams, TranscriptExportResult,
    TranscriptGetParams, TranscriptInfo, TranscriptPage,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::credentials::Redactor;
use crate::daemon::Daemon;
use crate::secrets::SecretStore;

/// File header: "CDTR", format version 1.
const MAGIC: &[u8; 8] = b"CDTR\0\0\0\x01";
/// The machine data key's keychain entry.
pub const KEY_ENTRY: &str = cortadis_daemon_protocol::paths::KEYCHAIN_TRANSCRIPT;
const AGENT_KEY_AAD: &[u8] = b"cortadis transcript agent key v1";
const EXT: &str = "tr";
const NONCE: usize = 24;
const MAX_PAGE: u32 = 1000;
const DAY: u64 = 86_400;
const MB: u64 = 1024 * 1024;
/// Larger frames mean a damaged file.
const MAX_FRAME: usize = 64 * 1024 * 1024;

type Key = [u8; 32];

/// Where finished transcripts go when an agent's `sync` is `on`.
pub trait SyncSink: Send + Sync {
    /// Upload one finished session. Err leaves it unsynced (kept locally).
    fn upload(&self, upload: &Upload) -> Result<(), String>;
}

/// A finished session, decrypted (and already redacted).
#[derive(Serialize)]
pub struct Upload {
    pub agent: String,
    pub info: TranscriptInfo,
    pub records: Vec<Record>,
}

/// The default sink until Cortadis can store transcripts.
///
/// TODO(cortadis-com/cortadis#385): upload to `FLAVOR.api_url` with the
/// agent's credentials once the server stores synced transcripts, shares
/// them read-only and links "open session" from room messages.
pub struct ServerSink;

impl SyncSink for ServerSink {
    fn upload(&self, _upload: &Upload) -> Result<(), String> {
        Err("transcript sync is not available on the server yet; kept on this machine".into())
    }
}

/// Writes each upload to `<dir>/<agent>/<id>.jsonl`: the test sink, and a
/// local mirror. Picked with `CORTADIS_SYNC_DIR`.
pub struct DirSink(pub PathBuf);

impl SyncSink for DirSink {
    fn upload(&self, u: &Upload) -> Result<(), String> {
        let dir = self.0.join(&u.agent);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let mut out = String::new();
        for r in &u.records {
            out.push_str(&serde_json::to_string(r).map_err(|e| e.to_string())?);
            out.push('\n');
        }
        std::fs::write(dir.join(format!("{}.jsonl", u.info.id)), out).map_err(|e| e.to_string())
    }
}

/// `CORTADIS_SYNC_DIR` picks a [`DirSink`]; else [`ServerSink`].
pub fn sink_from_env() -> Arc<dyn SyncSink> {
    match std::env::var_os("CORTADIS_SYNC_DIR").filter(|v| !v.is_empty()) {
        Some(d) => Arc::new(DirSink(PathBuf::from(d))),
        None => Arc::new(ServerSink),
    }
}

#[derive(Clone, Debug, Default)]
struct Settings {
    harness: String,
    keep_days: u32,
    max_mb: u64,
    sync: SyncMode,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Meta {
    id: String,
    session: u64,
    harness: String,
    started_at: u64,
    #[serde(default)]
    ended_at: Option<u64>,
    #[serde(default)]
    turns: u32,
    #[serde(default)]
    records: u64,
    #[serde(default)]
    synced: bool,
}

struct Writer {
    file: File,
    cipher: XChaCha20Poly1305,
    meta: Meta,
    size: u64,
    /// Frame index used as associated data (includes `acp` frames).
    frames: u64,
    /// Plaintext bytes of Output lines, for `history.tr` rotation.
    log_bytes: u64,
}

#[derive(Default)]
struct State {
    master: Option<Key>,
    agent_keys: HashMap<String, Key>,
    open: HashMap<String, Writer>,
    settings: HashMap<String, Settings>,
    timer: Option<tokio::task::AbortHandle>,
    /// Between-session history writers, by agent.
    idle: HashMap<String, Writer>,
    /// Agents whose history could not be opened (warned once).
    log_failed: std::collections::HashSet<String>,
    /// Agents whose old logs could not be copied at start; the next
    /// line tries again.
    unmigrated: std::collections::HashSet<String>,
    /// After a wipe: record nothing more.
    disabled: bool,
}

struct Shared {
    dir: PathBuf,
    state: Mutex<State>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Transcripts {
    shared: Arc<Shared>,
    sink: Arc<dyn SyncSink>,
}

impl Transcripts {
    pub fn new(dir: PathBuf, sink: Arc<dyn SyncSink>) -> Self {
        Self {
            shared: Arc::new(Shared {
                dir,
                state: Mutex::new(State::default()),
            }),
            sink,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.shared.lock()
    }

    fn agent_dir(&self, agent: &str) -> PathBuf {
        self.shared.dir.join(agent)
    }
}

// Time.

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn now_secs() -> u64 {
    now_ms() / 1000
}

// Crypto.

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("OS random numbers");
    b
}

fn cipher(key: &Key) -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new(key.into())
}

fn seal(c: &XChaCha20Poly1305, aad: &[u8], msg: &[u8]) -> Vec<u8> {
    let nonce: [u8; NONCE] = random();
    let ct = c
        .encrypt(XNonce::from_slice(&nonce), Payload { msg, aad })
        .expect("XChaCha20-Poly1305 seal");
    let mut out = Vec::with_capacity(NONCE + ct.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    out
}

fn unseal(c: &XChaCha20Poly1305, aad: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < NONCE {
        return None;
    }
    let (nonce, ct) = data.split_at(NONCE);
    c.decrypt(XNonce::from_slice(nonce), Payload { msg: ct, aad })
        .ok()
}

fn record_aad(id: &str, seq: u64) -> Vec<u8> {
    format!("{id}/{seq}").into_bytes()
}

const NO_MASTER: &str = "no transcript key in the keychain";

/// The machine key from the keychain, created on first use.
fn master(st: &mut State, secrets: &dyn SecretStore, create: bool) -> Result<Key, String> {
    if let Some(k) = st.master {
        return Ok(k);
    }
    let key = match secrets.get(KEY_ENTRY).map_err(|e| e.to_string())? {
        Some(s) => {
            let b = base64::decode(&s)?;
            Key::try_from(b.as_slice()).map_err(|_| "bad transcript key in the keychain")?
        }
        None if create => {
            let k: Key = random();
            secrets
                .set(KEY_ENTRY, &base64::encode(&k))
                .map_err(|e| e.to_string())?;
            k
        }
        None => return Err(NO_MASTER.into()),
    };
    st.master = Some(key);
    Ok(key)
}

/// The agent's key: `transcripts/<agent>/key`, sealed with the machine key.
fn agent_cipher(
    t: &Transcripts,
    st: &mut State,
    secrets: &dyn SecretStore,
    agent: &str,
    create: bool,
) -> Result<XChaCha20Poly1305, String> {
    if let Some(k) = st.agent_keys.get(agent) {
        return Ok(cipher(k));
    }
    let dir = t.agent_dir(agent);
    let path = dir.join("key");
    let key = match std::fs::read(&path) {
        Ok(sealed) => {
            // A keychain that cannot answer is an error; one that has no
            // machine key (or another one) means this agent's records are
            // unreadable for good.
            let m = match master(st, secrets, false) {
                Ok(m) => Some(m),
                Err(e) if e == NO_MASTER => None,
                Err(e) => return Err(e),
            };
            match m.and_then(|m| unseal(&cipher(&m), AGENT_KEY_AAD, &sealed)) {
                Some(plain) => {
                    Key::try_from(plain.as_slice()).map_err(|_| "bad agent transcript key")?
                }
                None if create => {
                    // Start over so recording goes on; what was sealed
                    // with the lost key stays unreadable either way.
                    let m = master(st, secrets, true)?;
                    let k: Key = random();
                    write_private(&path, &seal(&cipher(&m), AGENT_KEY_AAD, &k))
                        .map_err(|e| e.to_string())?;
                    log::warn!(
                        "agent {agent}: its transcript key no longer opens with this machine's key (keychain reset?); started a new one, older transcripts and log lines are unreadable"
                    );
                    k
                }
                None => return Err("the transcript key does not match this machine's key".into()),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
            let m = master(st, secrets, true)?;
            let k: Key = random();
            private_dir(&dir).map_err(|e| e.to_string())?;
            write_private(&path, &seal(&cipher(&m), AGENT_KEY_AAD, &k))
                .map_err(|e| e.to_string())?;
            k
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err("no transcript key for this agent".into());
        }
        Err(e) => return Err(e.to_string()),
    };
    st.agent_keys.insert(agent.to_string(), key);
    Ok(cipher(&key))
}

// Files.

fn private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn open_private(path: &Path, create_new: bool) -> std::io::Result<File> {
    let mut o = OpenOptions::new();
    if create_new {
        o.create_new(true).append(true);
    } else {
        o.write(true).create(true).truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    open_private(&tmp, false)?.write_all(data)?;
    std::fs::rename(tmp, path)
}

fn meta_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.meta"))
}

fn data_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.{EXT}"))
}

fn save_meta(dir: &Path, m: &Meta) {
    let s = serde_json::to_vec(m).unwrap_or_default();
    if let Err(e) = write_private(&meta_path(dir, &m.id), &s) {
        log::warn!("transcript meta {}: {e}", m.id);
    }
}

/// Sealed frames of a transcript file: `u32 LE length` then the sealed
/// record. A torn last frame (the daemon died mid-write) ends the file.
struct Frames<R: Read> {
    r: R,
}

impl<R: Read> Iterator for Frames<R> {
    type Item = Vec<u8>;
    fn next(&mut self) -> Option<Vec<u8>> {
        let mut len = [0u8; 4];
        self.r.read_exact(&mut len).ok()?;
        let len = u32::from_le_bytes(len) as usize;
        if len > MAX_FRAME {
            return None;
        }
        let mut buf = vec![0u8; len];
        self.r.read_exact(&mut buf).ok()?;
        Some(buf)
    }
}

fn frames(path: &Path) -> std::io::Result<Frames<BufReader<File>>> {
    let mut r = BufReader::new(File::open(path)?);
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(std::io::Error::other("not a transcript file"));
    }
    Ok(Frames { r })
}

/// One stored transcript as found on disk.
struct Stored {
    meta: Meta,
    size: u64,
    /// Last write, unix secs: the end time when the meta has none.
    modified: u64,
}

fn parse_id(id: &str) -> Option<(u64, u64)> {
    let (a, b) = id.split_once('-')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// Every transcript in an agent's folder, oldest first.
fn scan(dir: &Path) -> Vec<Stored> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for ent in rd.flatten() {
        let path = ent.path();
        if path.extension().and_then(|e| e.to_str()) != Some(EXT) {
            continue;
        }
        let Some(id) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        let Some((started_at, session)) = parse_id(&id) else {
            continue;
        };
        let md = ent.metadata().ok();
        let size = md.as_ref().map_or(0, |m| m.len());
        let modified = md
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(started_at, |d| d.as_secs());
        let meta = std::fs::read(meta_path(dir, &id))
            .ok()
            .and_then(|b| serde_json::from_slice::<Meta>(&b).ok())
            .unwrap_or_else(|| Meta {
                id: id.clone(),
                session,
                harness: String::new(),
                started_at,
                ended_at: None,
                turns: 0,
                records: frames(&path).map(|f| f.count() as u64).unwrap_or(0),
                synced: false,
            });
        out.push(Stored {
            meta,
            size,
            modified,
        });
    }
    out.sort_by_key(|s| (s.meta.started_at, s.meta.session));
    out
}

fn remove_transcript(dir: &Path, id: &str) {
    let _ = std::fs::remove_file(data_path(dir, id));
    let _ = std::fs::remove_file(meta_path(dir, id));
}

// Redaction.

/// `env` keys treated as secret without being listed in `secret_env`.
pub fn looks_secret(key: &str) -> bool {
    let k = key.to_ascii_uppercase();
    [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "API_KEY",
        "APIKEY",
        "PRIVATE_KEY",
        "ACCESS_KEY",
        "CREDENTIAL",
    ]
    .iter()
    .any(|w| k.contains(w))
}

/// Values of the spec's secret `env` keys.
pub fn secret_values(spec: &AgentSpec) -> impl Iterator<Item = &str> {
    spec.env
        .iter()
        .filter(|(k, _)| spec.secret_env.contains(k) || looks_secret(k))
        .map(|(_, v)| v.as_str())
}

fn redact_value(r: &Redactor, v: &mut Value) {
    match v {
        Value::String(s) => {
            if let std::borrow::Cow::Owned(o) = r.apply(s) {
                *s = o;
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|v| redact_value(r, v)),
        Value::Object(m) => m.values_mut().for_each(|v| redact_value(r, v)),
        _ => {}
    }
}

// Recording.

fn append(d: &Daemon, w: &mut Writer, entry: Entry) {
    let seq = w.meta.records;
    let Ok(mut v) = serde_json::to_value(Record {
        seq,
        at: now_ms(),
        entry,
    }) else {
        return;
    };
    redact_value(&d.redact, &mut v);
    if write_frame(w, &v) {
        w.meta.records += 1;
    }
}

fn write_frame(w: &mut Writer, v: &Value) -> bool {
    let plain = serde_json::to_vec(v).unwrap_or_default();
    let sealed = seal(&w.cipher, &record_aad(&w.meta.id, w.frames), &plain);
    let mut frame = Vec::with_capacity(4 + sealed.len());
    frame.extend_from_slice(&(sealed.len() as u32).to_le_bytes());
    frame.extend_from_slice(&sealed);
    match w.file.write_all(&frame) {
        Ok(()) => {
            w.size += frame.len() as u64;
            w.frames += 1;
            true
        }
        Err(e) => {
            log::warn!("transcript {}: {e}", w.meta.id);
            false
        }
    }
}

fn append_acp(d: &Daemon, w: &mut Writer, update: &Value) {
    let mut v = serde_json::json!({
        "seq": w.frames,
        "at": now_ms(),
        "type": "acp",
        "update": update,
    });
    redact_value(&d.redact, &mut v);
    write_frame(w, &v);
}

/// Take an agent's spec into account: retention, sync, harness, and its
/// secret `env` values for redaction.
pub fn configure(d: &Daemon, spec: &AgentSpec) {
    for v in secret_values(spec) {
        d.redact.add(v);
    }
    d.transcripts.lock().settings.insert(
        spec.name.clone(),
        Settings {
            harness: spec.harness.clone(),
            keep_days: spec.transcript_keep_days,
            max_mb: spec.transcript_max_mb,
            sync: spec.sync,
        },
    );
}

/// Daemon start: read every agent's settings, move old plaintext logs
/// in, prune, set the timer.
pub fn boot(d: &Daemon) {
    for info in d.agents.list(true) {
        configure(d, &info.spec);
    }
    migrate_plain_logs(d);
    prune_all(&d.transcripts.shared);
    schedule(&d.transcripts.shared);
}

/// Record what a daemon event says. Called for every event.
pub fn observe(d: &Daemon, ev: &Event) {
    match ev {
        Event::AgentCreated { agent } | Event::AgentUpdated { agent } => configure(d, &agent.spec),
        Event::AgentRemoved { name } => remove_agent(d, name),
        Event::SessionStarted { name, session, pid } => start(d, name, *session, *pid),
        Event::SessionOutput { .. } => {
            // Published lines are stored by [`log_line`], including those
            // between sessions and the exact prompt / tool / decision text.
        }
        Event::AcpUpdate {
            name,
            session,
            update,
            ..
        } => with_writer(d, name, Some(*session), |w| append_acp(d, w, update)),
        Event::SessionTurnEnded {
            name,
            session,
            stop_reason,
            usage,
            ..
        } => with_writer(d, name, Some(*session), |w| {
            w.meta.turns += 1;
            append(
                d,
                w,
                Entry::TurnEnded {
                    stop_reason: stop_reason.clone(),
                    usage: usage.clone(),
                },
            )
        }),
        Event::DecisionRequested { decision } => {
            with_writer(d, &decision.agent, decision.session, |w| {
                append(
                    d,
                    w,
                    Entry::Decision {
                        id: decision.id.clone(),
                        kind: word(&decision.kind),
                        prompt: decision.prompt.clone(),
                        options: decision.options.iter().map(|o| o.id.clone()).collect(),
                    },
                )
            })
        }
        Event::DecisionResolved { id, agent, answer } => with_writer(d, agent, None, |w| {
            append(
                d,
                w,
                Entry::Answer {
                    id: id.clone(),
                    option: answer.option.clone(),
                    text: answer.text.clone(),
                    by: answer.by.clone(),
                    via: answer.via.clone(),
                },
            )
        }),
        Event::SessionExited { name, exit } => {
            let ended = {
                let mut st = d.transcripts.lock();
                match st.open.get(name) {
                    Some(w) if w.meta.session == exit.session => {
                        let mut w = st.open.remove(name).expect("checked");
                        append(
                            d,
                            &mut w,
                            Entry::End {
                                reason: word(&exit.reason),
                                code: exit.code,
                                signal: exit.signal,
                            },
                        );
                        w.meta.ended_at = Some(now_secs());
                        save_meta(&d.transcripts.agent_dir(name), &w.meta);
                        let sync = st
                            .settings
                            .get(name)
                            .is_some_and(|s| s.sync == SyncMode::On);
                        Some((w.meta.id.clone(), sync))
                    }
                    _ => None,
                }
            };
            if let Some((id, sync)) = ended {
                prune_agent(&d.transcripts.shared, name);
                schedule(&d.transcripts.shared);
                if sync {
                    upload(d, name, &id);
                }
            }
        }
        _ => {}
    }
}

fn word<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".into())
}

/// Run `f` on the agent's open transcript if it belongs to `session` (any
/// open one for None).
fn with_writer(d: &Daemon, agent: &str, session: Option<u64>, f: impl FnOnce(&mut Writer)) {
    let mut st = d.transcripts.lock();
    if let Some(w) = st.open.get_mut(agent)
        && session.is_none_or(|s| s == w.meta.session)
    {
        f(w);
    }
}

fn start(d: &Daemon, name: &str, session: u64, pid: u32) {
    let t = &d.transcripts;
    let mut st = t.lock();
    if st.disabled {
        return;
    }
    let c = match agent_cipher(t, &mut st, d.secrets.as_ref(), name, true) {
        Ok(c) => c,
        Err(e) => {
            log::warn!("agent {name}: no transcript for session {session}: {e}");
            return;
        }
    };
    let started_at = now_secs();
    let id = format!("{started_at}-{session}");
    let dir = t.agent_dir(name);
    let file = match open_private(&data_path(&dir, &id), true).and_then(|mut f| {
        f.write_all(MAGIC)?;
        Ok(f)
    }) {
        Ok(f) => f,
        Err(e) => {
            log::warn!("agent {name}: transcript {id}: {e}");
            return;
        }
    };
    let harness = st
        .settings
        .get(name)
        .map(|s| s.harness.clone())
        .unwrap_or_default();
    let meta = Meta {
        id,
        session,
        harness: harness.clone(),
        started_at,
        ended_at: None,
        turns: 0,
        records: 0,
        synced: false,
    };
    save_meta(&dir, &meta);
    let mut w = Writer {
        file,
        cipher: c,
        meta,
        size: MAGIC.len() as u64,
        frames: 0,
        log_bytes: 0,
    };
    append(
        d,
        &mut w,
        Entry::Start {
            session,
            harness,
            pid,
        },
    );
    st.open.insert(name.to_string(), w);
}

/// A prompt sent to the harness.
pub fn prompt(
    d: &Daemon,
    agent: &str,
    session: u64,
    text: &str,
    origin: Origin,
    requested_by: Option<String>,
) {
    with_writer(d, agent, Some(session), |w| {
        append(
            d,
            w,
            Entry::Prompt {
                text: text.to_string(),
                origin,
                requested_by,
            },
        )
    });
}

/// A tool call started or changed.
pub fn tool(
    d: &Daemon,
    agent: &str,
    session: u64,
    id: String,
    title: Option<String>,
    kind: Option<String>,
    status: Option<String>,
) {
    with_writer(d, agent, Some(session), |w| {
        append(
            d,
            w,
            Entry::Tool {
                id,
                title,
                kind,
                status,
            },
        )
    });
}

/// `agent.rm`: delete the agent's transcripts and its key.
fn remove_agent(d: &Daemon, name: &str) {
    let t = &d.transcripts;
    {
        let mut st = t.lock();
        st.open.remove(name);
        st.idle.remove(name);
        st.log_failed.remove(name);
        st.unmigrated.remove(name);
        st.agent_keys.remove(name);
        st.settings.remove(name);
    }
    let dir = t.agent_dir(name);
    if let Err(e) = std::fs::remove_dir_all(&dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("removing transcripts of {name}: {e}");
    }
}

/// A stopped agent was renamed.
pub fn rename(d: &Daemon, from: &str, to: &str) {
    let t = &d.transcripts;
    let mut st = t.lock();
    st.idle.remove(from);
    st.idle.remove(to);
    if st.unmigrated.remove(from) {
        let plain = d.paths.legacy_agent_logs_dir();
        for (a, b) in plain_logs(&plain, from).iter().zip(plain_logs(&plain, to)) {
            let _ = std::fs::rename(a, b);
        }
        st.unmigrated.insert(to.to_string());
    }
    if let Some(k) = st.agent_keys.remove(from) {
        st.agent_keys.insert(to.to_string(), k);
    }
    if let Some(s) = st.settings.remove(from) {
        st.settings.insert(to.to_string(), s);
    }
    let (a, b) = (t.agent_dir(from), t.agent_dir(to));
    if a.exists()
        && let Err(e) = std::fs::rename(&a, &b)
    {
        log::warn!("moving transcripts of {from} to {to}: {e}");
    }
}

/// Stop recording for good (`service.uninstall` with `wipe`).
pub fn disable(d: &Daemon) {
    let mut st = d.transcripts.lock();
    st.disabled = true;
    st.open.clear();
    st.idle.clear();
    st.master = None;
    st.agent_keys.clear();
    if let Some(t) = st.timer.take() {
        t.abort();
    }
}

// History: published lines and attach replay live in the transcripts.

/// Session log header used by older daemons: "CDLG", format version 1,
/// then a random 16-byte file id.
const LOG_MAGIC: &[u8; 8] = b"CDLG\0\0\0\x01";
const LOG_FILE: &str = "session.log";
const HISTORY_ID: &str = "history";
const HISTORY_FILE: &str = "history.tr";
/// Replay kept for `agent.attach`, in bytes of JSON.
const REPLAY_BYTES: usize = 256 * 1024;

#[derive(Serialize, Deserialize)]
struct LogLine {
    at: u64,
    stream: OutputStream,
    text: String,
}

fn log_aad(id: &[u8; 16], seq: u64) -> Vec<u8> {
    let mut a = b"log/".to_vec();
    a.extend_from_slice(id);
    a.extend_from_slice(format!("/{seq}").as_bytes());
    a
}

/// A session log file: its id, its sealed frames, and the length of the
/// whole frames (a torn last one is not counted).
fn read_log(path: &Path) -> std::io::Result<([u8; 16], Vec<Vec<u8>>, u64)> {
    let mut r = BufReader::new(File::open(path)?);
    let mut head = [0u8; 24];
    r.read_exact(&mut head)?;
    if &head[..8] != LOG_MAGIC {
        return Err(std::io::Error::other("not a session log"));
    }
    let id: [u8; 16] = head[8..].try_into().expect("16 bytes");
    let mut len = head.len() as u64;
    let mut out = Vec::new();
    for f in (Frames { r }) {
        len += 4 + f.len() as u64;
        out.push(f);
    }
    Ok((id, out, len))
}

fn open_log_frames<'a>(
    c: &'a XChaCha20Poly1305,
    id: [u8; 16],
    frames: &'a [Vec<u8>],
) -> impl Iterator<Item = LogLine> + 'a {
    frames.iter().enumerate().filter_map(move |(seq, f)| {
        unseal(c, &log_aad(&id, seq as u64), f)
            .and_then(|b| serde_json::from_slice::<LogLine>(&b).ok())
    })
}

fn history_path(dir: &Path) -> PathBuf {
    dir.join(HISTORY_FILE)
}

fn migrated_path(dir: &Path) -> PathBuf {
    dir.join("history.migrated")
}

fn migrated_at(dir: &Path) -> Option<u64> {
    std::fs::read_to_string(migrated_path(dir))
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

/// Frames of a transcript, and the byte length of the whole frames.
fn read_tr(path: &Path) -> std::io::Result<(Vec<Vec<u8>>, u64)> {
    let mut r = BufReader::new(File::open(path)?);
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(std::io::Error::other("not a transcript file"));
    }
    let mut len = MAGIC.len() as u64;
    let mut out = Vec::new();
    for f in (Frames { r }) {
        len += 4 + f.len() as u64;
        out.push(f);
    }
    Ok((out, len))
}

fn open_history(dir: &Path, cipher: XChaCha20Poly1305) -> std::io::Result<Writer> {
    private_dir(dir)?;
    let path = history_path(dir);
    if let Ok((frames, len)) = read_tr(&path) {
        let mut file = OpenOptions::new().write(true).open(&path)?;
        file.set_len(len)?;
        file.seek(SeekFrom::Start(len))?;
        let mut log_bytes = 0u64;
        let mut records = 0u64;
        for (seq, sealed) in frames.iter().enumerate() {
            let Some(plain) = unseal(&cipher, &record_aad(HISTORY_ID, seq as u64), sealed) else {
                continue;
            };
            let Ok(v) = serde_json::from_slice::<Value>(&plain) else {
                continue;
            };
            if v.get("type").and_then(Value::as_str) == Some("output") {
                if let Some(t) = v.get("text").and_then(Value::as_str) {
                    log_bytes += t.len() as u64 + 1;
                }
                records += 1;
            } else if v.get("type").and_then(Value::as_str) != Some("acp") {
                records += 1;
            }
        }
        return Ok(Writer {
            file,
            cipher,
            meta: Meta {
                id: HISTORY_ID.into(),
                session: 0,
                harness: String::new(),
                started_at: 0,
                ended_at: None,
                turns: 0,
                records,
                synced: false,
            },
            size: len,
            frames: frames.len() as u64,
            log_bytes,
        });
    }
    let mut file = open_private(&path, false)?;
    file.write_all(MAGIC)?;
    Ok(Writer {
        file,
        cipher,
        meta: Meta {
            id: HISTORY_ID.into(),
            session: 0,
            harness: String::new(),
            started_at: now_secs(),
            ended_at: None,
            turns: 0,
            records: 0,
            synced: false,
        },
        size: MAGIC.len() as u64,
        frames: 0,
        log_bytes: 0,
    })
}

fn ensure_idle(d: &Daemon, st: &mut State, name: &str) -> Result<(), String> {
    if st.idle.contains_key(name) {
        return Ok(());
    }
    if st.unmigrated.contains(name) {
        migrate_agent_logs(d, st, name)?;
        st.unmigrated.remove(name);
    }
    let t = &d.transcripts;
    let c = agent_cipher(t, st, d.secrets.as_ref(), name, true)?;
    match open_history(&t.agent_dir(name), c) {
        Ok(w) => {
            st.log_failed.remove(name);
            st.idle.insert(name.to_string(), w);
            Ok(())
        }
        Err(e) => Err(e.to_string()),
    }
}

fn rotate_history(d: &Daemon, st: &mut State, name: &str) {
    let Some(w) = st.idle.remove(name) else {
        return;
    };
    let cipher = w.cipher.clone();
    drop(w);
    let dir = d.transcripts.agent_dir(name);
    let path = history_path(&dir);
    let rotated = dir.join("history.tr.1");
    match std::fs::rename(&path, &rotated).and_then(|()| open_history(&dir, cipher)) {
        Ok(w) => {
            st.idle.insert(name.to_string(), w);
        }
        Err(e) => log::warn!("agent {name}: history: {e}"),
    }
}

/// Append a (redacted) published line to the transcript store.
pub fn log_line(d: &Daemon, name: &str, stream: OutputStream, text: &str) {
    let t = &d.transcripts;
    let mut st = t.lock();
    if st.disabled {
        return;
    }
    if st.open.contains_key(name) {
        let w = st.open.get_mut(name).expect("checked");
        append(
            d,
            w,
            Entry::Output {
                stream,
                text: text.to_string(),
            },
        );
        w.log_bytes += text.len() as u64 + 1;
        return;
    }
    if let Err(e) = ensure_idle(d, &mut st, name) {
        if st.log_failed.insert(name.to_string()) {
            log::warn!("agent {name}: no history: {e}");
        }
        return;
    }
    let len = text.len() as u64 + 1;
    let rotate = st
        .idle
        .get(name)
        .is_some_and(|w| w.log_bytes > 0 && w.log_bytes + len > d.config.agent_log_max_bytes);
    if rotate {
        rotate_history(d, &mut st, name);
        if !st.idle.contains_key(name) {
            return;
        }
    }
    let w = st.idle.get_mut(name).expect("opened above");
    append(
        d,
        w,
        Entry::Output {
            stream,
            text: text.to_string(),
        },
    );
    w.log_bytes += len;
}

fn output_lines(
    c: &XChaCha20Poly1305,
    id: &str,
    path: &Path,
    after: Option<u64>,
) -> Vec<(u64, u64, String)> {
    let Ok(fr) = frames(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (seq, sealed) in fr.enumerate() {
        let Some(plain) = unseal(c, &record_aad(id, seq as u64), &sealed) else {
            continue;
        };
        let Ok(v) = serde_json::from_slice::<Value>(&plain) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("output") {
            continue;
        }
        let at = v.get("at").and_then(Value::as_u64).unwrap_or(0);
        if after.is_some_and(|t| at < t) {
            continue;
        }
        let text = v
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        out.push((at, seq as u64, text));
    }
    out
}

/// Published lines from the transcript store, oldest first (empty without a key).
pub fn log_lines(d: &Daemon, name: &str) -> Vec<String> {
    let t = &d.transcripts;
    let dir = t.agent_dir(name);
    let cipher = {
        let mut st = t.lock();
        let Ok(c) = agent_cipher(t, &mut st, d.secrets.as_ref(), name, false) else {
            return Vec::new();
        };
        c
    };
    let after = migrated_at(&dir);
    let mut rows = Vec::new();
    let mut push = |src: u64, lines: Vec<(u64, u64, String)>| {
        rows.extend(lines.into_iter().map(|(at, seq, t)| (at, src, seq, t)));
    };
    let rotated = dir.join("history.tr.1");
    if rotated.exists() {
        push(0, output_lines(&cipher, HISTORY_ID, &rotated, None));
    }
    push(
        1,
        output_lines(&cipher, HISTORY_ID, &history_path(&dir), None),
    );
    for (i, s) in scan(&dir).into_iter().enumerate() {
        push(
            2 + i as u64,
            output_lines(&cipher, &s.meta.id, &data_path(&dir, &s.meta.id), after),
        );
    }
    rows.sort_by_key(|(at, src, seq, _)| (*at, *src, *seq));
    let mut lines: Vec<String> = rows.into_iter().map(|(_, _, _, t)| t).collect();
    // Split as the plaintext log was: a stored line may itself contain newlines.
    let mut text = String::new();
    for l in &lines {
        text.push_str(l);
        text.push('\n');
    }
    lines = text.lines().map(str::to_string).collect();
    let cap = d.config.agent_log_max_bytes;
    if cap > 0 {
        let mut bytes = 0u64;
        let mut keep = 0usize;
        for l in lines.iter().rev() {
            let n = l.len() as u64 + 1;
            if bytes > 0 && bytes + n > cap {
                break;
            }
            bytes += n;
            keep += 1;
        }
        if keep < lines.len() {
            lines.drain(..lines.len() - keep);
        }
    }
    lines
}

fn chunk_kind(u: &Value) -> Option<&str> {
    let k = u.get("sessionUpdate")?.as_str()?;
    matches!(
        k,
        "agent_message_chunk" | "agent_thought_chunk" | "user_message_chunk"
    )
    .then_some(k)
}

fn chunk_text(u: &Value) -> Option<String> {
    (u.pointer("/content/type")?.as_str()? == "text")
        .then(|| u.pointer("/content/text")?.as_str().map(str::to_string))
        .flatten()
}

fn join_replay(items: &mut Vec<(Value, usize)>, bytes: &mut usize, update: Value) {
    if let (Some(kind), Some(text)) = (chunk_kind(&update), chunk_text(&update))
        && let Some((last, size)) = items.last_mut()
        && chunk_kind(last) == Some(kind)
        && let Some(prev) = last.pointer_mut("/content/text")
        && let Some(p) = prev.as_str()
    {
        *prev = Value::String(format!("{p}{text}"));
        *size += text.len();
        *bytes += text.len();
    } else {
        let size = update.to_string().len();
        items.push((update, size));
        *bytes += size;
    }
    while *bytes > REPLAY_BYTES && items.len() > 1 {
        let (_, n) = items.remove(0);
        *bytes -= n;
    }
}

/// Last ACP updates of the agent's current or newest transcript, oldest first.
pub fn replay(d: &Daemon, name: &str) -> Vec<Value> {
    let t = &d.transcripts;
    let dir = t.agent_dir(name);
    let (cipher, id) = {
        let st = t.lock();
        let id = st
            .open
            .get(name)
            .map(|w| w.meta.id.clone())
            .or_else(|| scan(&dir).last().map(|s| s.meta.id.clone()));
        let Some(id) = id else {
            return Vec::new();
        };
        drop(st);
        let Ok(c) = agent_cipher(t, &mut t.lock(), d.secrets.as_ref(), name, false) else {
            return Vec::new();
        };
        (c, id)
    };
    let Ok(fr) = frames(&data_path(&dir, &id)) else {
        return Vec::new();
    };
    let mut items: Vec<(Value, usize)> = Vec::new();
    let mut bytes = 0usize;
    let mut commands = None;
    for (seq, sealed) in fr.enumerate() {
        let Some(plain) = unseal(&cipher, &record_aad(&id, seq as u64), &sealed) else {
            continue;
        };
        let Ok(v) = serde_json::from_slice::<Value>(&plain) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("acp") {
            continue;
        }
        let Some(update) = v.get("update").cloned() else {
            continue;
        };
        if update.get("sessionUpdate").and_then(Value::as_str) == Some("available_commands_update")
        {
            commands = Some(update);
        } else {
            join_replay(&mut items, &mut bytes, update);
        }
    }
    let mut out: Vec<Value> = items.into_iter().map(|(v, _)| v).collect();
    if let Some(cmds) = commands {
        out.push(cmds);
    }
    out
}

/// Copy old plaintext and encrypted session logs into `history.tr` once.
/// The old files stay on disk.
fn migrate_plain_logs(d: &Daemon) {
    for info in d.agents.list(true) {
        let name = &info.spec.name;
        let mut st = d.transcripts.lock();
        if let Err(e) = migrate_agent_logs(d, &mut st, name) {
            log::warn!("agent {name}: old session log not copied yet: {e}");
            st.unmigrated.insert(name.clone());
        }
    }
}

fn plain_logs(dir: &Path, name: &str) -> [PathBuf; 2] {
    let base = dir.join(format!("{name}.log"));
    [crate::logging::numbered(&base, 1), base]
}

fn migrate_agent_logs(d: &Daemon, st: &mut State, name: &str) -> Result<(), String> {
    let t = &d.transcripts;
    let dir = t.agent_dir(name);
    if history_path(&dir).exists() || migrated_path(&dir).exists() {
        return Ok(());
    }
    let plain = d.paths.legacy_agent_logs_dir();
    let old_plain = plain_logs(&plain, name);
    let enc = dir.join(LOG_FILE);
    let enc1 = crate::logging::numbered(&enc, 1);
    let has_plain = old_plain.iter().any(|p| p.exists());
    let has_enc = enc.exists() || enc1.exists();
    if !has_plain && !has_enc {
        return Ok(());
    }
    let c = agent_cipher(t, st, d.secrets.as_ref(), name, true)?;
    let mut w = open_history(&dir, c.clone()).map_err(|e| e.to_string())?;
    let mut push = |text: &str| {
        let line = d.redact.apply(text);
        w.log_bytes += line.len() as u64 + 1;
        append(
            d,
            &mut w,
            Entry::Output {
                stream: OutputStream::Daemon,
                text: line.into_owned(),
            },
        );
    };
    if has_enc {
        for path in [&enc1, &enc] {
            if let Ok((id, frames, _)) = read_log(path) {
                for l in open_log_frames(&c, id, &frames) {
                    push(&l.text);
                }
            }
        }
    } else {
        for path in &old_plain {
            let bytes = match std::fs::read(path) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("{}: {e}", path.display())),
            };
            for line in String::from_utf8_lossy(&bytes).lines() {
                push(line);
            }
        }
    }
    drop(w);
    let at = now_ms();
    write_private(&migrated_path(&dir), at.to_string().as_bytes()).map_err(|e| e.to_string())?;
    log::info!("agent {name}: copied the old session log into the transcript history");
    Ok(())
}

// Retention.

fn prune_agent(shared: &Shared, agent: &str) {
    let (settings, active) = {
        let st = shared.lock();
        (
            st.settings.get(agent).cloned(),
            st.open.get(agent).map(|w| w.meta.id.clone()),
        )
    };
    let Some(s) = settings else { return };
    prune_dir(&shared.dir.join(agent), &s, active.as_deref(), now_secs());
}

fn ended(t: &Stored) -> u64 {
    t.meta.ended_at.unwrap_or(t.modified)
}

/// Delete expired transcripts, then the oldest past the size cap. The
/// running session's transcript is never deleted.
fn prune_dir(dir: &Path, s: &Settings, active: Option<&str>, now: u64) -> usize {
    let mut list = scan(dir);
    list.retain(|t| Some(t.meta.id.as_str()) != active);
    let mut removed = 0;
    if s.keep_days > 0 {
        let cutoff = now.saturating_sub(s.keep_days as u64 * DAY);
        list.retain(|t| {
            if ended(t) < cutoff {
                remove_transcript(dir, &t.meta.id);
                removed += 1;
                false
            } else {
                true
            }
        });
    }
    if s.max_mb > 0 {
        let active_size = active
            .and_then(|id| std::fs::metadata(data_path(dir, id)).ok())
            .map_or(0, |m| m.len());
        let history_size = std::fs::metadata(history_path(dir))
            .map(|m| m.len())
            .unwrap_or(0)
            + std::fs::metadata(dir.join("history.tr.1"))
                .map(|m| m.len())
                .unwrap_or(0);
        let mut total: u64 = active_size + history_size + list.iter().map(|t| t.size).sum::<u64>();
        for t in &list {
            if total <= s.max_mb * MB {
                break;
            }
            remove_transcript(dir, &t.meta.id);
            total -= t.size;
            removed += 1;
        }
    }
    removed
}

fn prune_all(shared: &Shared) {
    let agents: Vec<String> = shared.lock().settings.keys().cloned().collect();
    for a in agents {
        prune_agent(shared, &a);
    }
}

/// When the next transcript expires, unix secs.
fn next_expiry(shared: &Shared) -> Option<u64> {
    let (settings, active): (Vec<(String, Settings)>, HashMap<String, String>) = {
        let st = shared.lock();
        (
            st.settings
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            st.open
                .iter()
                .map(|(k, w)| (k.clone(), w.meta.id.clone()))
                .collect(),
        )
    };
    settings
        .iter()
        .filter(|(_, s)| s.keep_days > 0)
        .filter_map(|(a, s)| {
            scan(&shared.dir.join(a))
                .iter()
                .filter(|t| active.get(a) != Some(&t.meta.id))
                .map(|t| ended(t) + s.keep_days as u64 * DAY)
                .min()
        })
        .min()
}

/// One timer for the next expiry; it prunes and sets the next one.
fn schedule(shared: &Arc<Shared>) {
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let next = next_expiry(shared);
    let mut st = shared.lock();
    if let Some(t) = st.timer.take() {
        t.abort();
    }
    let Some(at) = next else { return };
    if st.disabled {
        return;
    }
    let wait = std::time::Duration::from_secs(at.saturating_sub(now_secs()) + 1);
    let sh = shared.clone();
    let task = rt.spawn(async move {
        tokio::time::sleep(wait).await;
        prune_all(&sh);
        // Clear our own handle so `schedule` does not abort this task.
        sh.lock().timer = None;
        schedule(&sh);
    });
    st.timer = Some(task.abort_handle());
}

// Sync.

fn upload(d: &Daemon, agent: &str, id: &str) {
    let t = &d.transcripts;
    let c = match agent_cipher(t, &mut t.lock(), d.secrets.as_ref(), agent, false) {
        Ok(c) => c,
        Err(_) => return,
    };
    let dir = t.agent_dir(agent);
    let shared = t.shared.clone();
    let sink = t.sink.clone();
    let agent = agent.to_string();
    let id = id.to_string();
    let job = move || {
        let Some(info) = info_for(&shared, &agent, &id) else {
            return;
        };
        let Ok(records) = read_records(&dir, &id, &c, 0, usize::MAX) else {
            return;
        };
        let up = Upload {
            agent: agent.clone(),
            info,
            records,
        };
        match sink.upload(&up) {
            Ok(()) => {
                if let Some(mut m) = std::fs::read(meta_path(&dir, &id))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Meta>(&b).ok())
                {
                    m.synced = true;
                    save_meta(&dir, &m);
                }
                log::info!("agent {agent}: transcript {id} synced");
            }
            Err(e) => log::info!("agent {agent}: transcript {id} not synced: {e}"),
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(rt) => {
            rt.spawn_blocking(job);
        }
        Err(_) => job(),
    }
}

// Reading.

fn info_of(s: &Stored, active: Option<&Writer>) -> TranscriptInfo {
    let (m, size, is_active) = match active {
        Some(w) if w.meta.id == s.meta.id => (&w.meta, w.size, true),
        _ => (&s.meta, s.size, false),
    };
    TranscriptInfo {
        id: m.id.clone(),
        session: m.session,
        harness: m.harness.clone(),
        started_at: m.started_at,
        ended_at: m.ended_at,
        size,
        turns: m.turns,
        records: m.records,
        active: is_active,
        synced: m.synced,
    }
}

fn info_for(shared: &Shared, agent: &str, id: &str) -> Option<TranscriptInfo> {
    let list = scan(&shared.dir.join(agent));
    let st = shared.lock();
    list.iter()
        .find(|s| s.meta.id == id)
        .map(|s| info_of(s, st.open.get(agent)))
}

fn read_records(
    dir: &Path,
    id: &str,
    c: &XChaCha20Poly1305,
    from: u64,
    limit: usize,
) -> Result<Vec<Record>, RpcError> {
    let fr = frames(&data_path(dir, id))
        .map_err(|e| RpcError::new(codes::INTERNAL_ERROR, format!("transcript {id}: {e}")))?;
    let mut out = Vec::new();
    let mut public = 0u64;
    for (seq, sealed) in fr.enumerate() {
        let seq = seq as u64;
        let plain = unseal(c, &record_aad(id, seq), &sealed).ok_or_else(|| {
            RpcError::new(
                codes::INTERNAL_ERROR,
                format!("transcript {id}: record {seq} does not decrypt"),
            )
        })?;
        let v: Value = serde_json::from_slice(&plain).map_err(|e| {
            RpcError::new(
                codes::INTERNAL_ERROR,
                format!("transcript {id}: record {seq}: {e}"),
            )
        })?;
        if v.get("type").and_then(Value::as_str) == Some("acp") {
            continue;
        }
        if public < from {
            public += 1;
            continue;
        }
        if out.len() >= limit {
            break;
        }
        let r: Record = serde_json::from_value(v).map_err(|e| {
            RpcError::new(
                codes::INTERNAL_ERROR,
                format!("transcript {id}: record {seq}: {e}"),
            )
        })?;
        out.push(r);
        public += 1;
    }
    Ok(out)
}

/// `transcript.list`, newest first.
pub fn list(d: &Daemon, agent: &str) -> Result<Vec<TranscriptInfo>, RpcError> {
    d.agents.info(agent)?;
    let list = scan(&d.transcripts.agent_dir(agent));
    let st = d.transcripts.lock();
    let mut v: Vec<TranscriptInfo> = list
        .iter()
        .map(|s| info_of(s, st.open.get(agent)))
        .collect();
    v.reverse();
    Ok(v)
}

/// The transcript `session` names: an id, a session number (its newest
/// transcript) or `last`.
fn resolve(d: &Daemon, agent: &str, session: &str) -> Result<TranscriptInfo, RpcError> {
    let all = list(d, agent)?;
    let found = match session {
        "last" | "latest" => all.first(),
        s => all.iter().find(|t| t.id == s).or_else(|| {
            s.parse::<u64>()
                .ok()
                .and_then(|n| all.iter().find(|t| t.session == n))
        }),
    };
    found.cloned().ok_or_else(|| {
        RpcError::new(
            codes::NOT_FOUND,
            format!("{agent} has no transcript {session:?}"),
        )
    })
}

fn reader(d: &Daemon, agent: &str) -> Result<XChaCha20Poly1305, RpcError> {
    let t = &d.transcripts;
    agent_cipher(t, &mut t.lock(), d.secrets.as_ref(), agent, false).map_err(|e| {
        RpcError::new(
            codes::INTERNAL_ERROR,
            format!("{agent}'s transcripts cannot be read: {e}"),
        )
    })
}

/// `transcript.get`.
pub fn get(d: &Daemon, p: &TranscriptGetParams) -> Result<TranscriptPage, RpcError> {
    let info = resolve(d, &p.agent, &p.session)?;
    let c = reader(d, &p.agent)?;
    let from = p.from.unwrap_or(0);
    let limit = p.limit.unwrap_or(MAX_PAGE).clamp(1, MAX_PAGE) as usize;
    // One more than asked tells whether there is a next page.
    let mut records = read_records(
        &d.transcripts.agent_dir(&p.agent),
        &info.id,
        &c,
        from,
        limit + 1,
    )?;
    let next = (records.len() > limit).then(|| {
        records.truncate(limit);
        from + limit as u64
    });
    Ok(TranscriptPage {
        info,
        records,
        next,
    })
}

/// `transcript.export`.
pub fn export(d: &Daemon, p: &TranscriptExportParams) -> Result<TranscriptExportResult, RpcError> {
    let info = resolve(d, &p.agent, &p.session)?;
    let c = reader(d, &p.agent)?;
    let records = read_records(
        &d.transcripts.agent_dir(&p.agent),
        &info.id,
        &c,
        0,
        usize::MAX,
    )?;
    let content = match p.format {
        ExportFormat::Jsonl => {
            let mut s = String::new();
            for r in &records {
                s.push_str(&serde_json::to_string(r).unwrap_or_default());
                s.push('\n');
            }
            s
        }
        ExportFormat::Markdown => markdown(&p.agent, &info, &records),
    };
    Ok(TranscriptExportResult {
        id: info.id,
        format: p.format,
        content,
    })
}

/// `2026-01-02 03:04:05 UTC`.
fn utc(secs: u64) -> String {
    let days = (secs / DAY) as i64;
    let rem = secs % DAY;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// A readable transcript: prompts as quotes, replies as text, the rest as
/// short marked lines. ASCII only, apart from what the session said.
pub fn markdown(agent: &str, info: &TranscriptInfo, records: &[Record]) -> String {
    let mut out = format!("# {agent}: session {}\n\n", info.session);
    out.push_str(&format!("- Transcript: {}\n", info.id));
    if !info.harness.is_empty() {
        out.push_str(&format!("- Harness: {}\n", info.harness));
    }
    out.push_str(&format!("- Started: {}\n", utc(info.started_at)));
    if let Some(e) = info.ended_at {
        out.push_str(&format!("- Ended: {}\n", utc(e)));
    }
    out.push_str(&format!("- Turns: {}\n", info.turns));
    // Consecutive lines of one stream stay together.
    let mut last: Option<&'static str> = None;
    for r in records {
        let (group, text): (&'static str, String) = match &r.entry {
            Entry::Start { .. } => continue,
            Entry::Prompt {
                text,
                origin,
                requested_by,
            } => {
                let who = requested_by
                    .as_deref()
                    .map_or(origin.to_string(), |b| format!("{b}, {origin}"));
                let quoted: Vec<String> = text.lines().map(|l| format!("> {l}")).collect();
                (
                    "prompt",
                    format!("## Prompt ({who})\n\n{}", quoted.join("\n")),
                )
            }
            Entry::Output { stream, text } => match stream {
                OutputStream::Agent => ("agent", text.clone()),
                OutputStream::Thought => ("thought", format!("> _thinking:_ {text}")),
                OutputStream::Plan => ("plan", format!("- plan: {text}")),
                OutputStream::Usage => ("usage", format!("_usage: {text}_")),
                OutputStream::Tool => ("tool", format!("- tool: {text}")),
                other => ("log", format!("    {}: {text}", word(other))),
            },
            Entry::Tool {
                id,
                title,
                kind,
                status,
            } => {
                let mut s = format!("- tool: {}", title.as_deref().unwrap_or(id));
                if let Some(k) = kind {
                    s.push_str(&format!(" [{k}]"));
                }
                if let Some(st) = status {
                    s.push_str(&format!(" {st}"));
                }
                ("tool", s)
            }
            Entry::Decision {
                id,
                kind,
                prompt,
                options,
            } => (
                "decision",
                format!(
                    "**Decision {id}** ({kind}): {prompt} [{}]",
                    options.join(" / ")
                ),
            ),
            Entry::Answer {
                id,
                option,
                text,
                by,
                via,
            } => {
                let what = option.as_deref().or(text.as_deref()).unwrap_or("none");
                (
                    "decision",
                    format!("**Answer {id}**: {what} by {by} via {via}"),
                )
            }
            Entry::TurnEnded { stop_reason, usage } => {
                let cost = usage
                    .as_ref()
                    .and_then(|u| u.cost.map(|c| (c, u.currency.clone().unwrap_or_default())))
                    .map(|(c, cur)| format!(", cost {c:.4} {cur}"))
                    .unwrap_or_default();
                (
                    "turn",
                    format!("_turn ended: {stop_reason}{}_", cost.trim_end()),
                )
            }
            Entry::End {
                reason,
                code,
                signal,
            } => {
                let mut s = format!("_session ended: {reason}");
                if let Some(c) = code {
                    s.push_str(&format!(", status {c}"));
                }
                if let Some(sg) = signal {
                    s.push_str(&format!(", signal {sg}"));
                }
                s.push('_');
                ("end", s)
            }
        };
        let joined = matches!(
            group,
            "agent" | "tool" | "plan" | "log" | "decision" | "thought"
        );
        if last == Some(group) && joined {
            out.push('\n');
        } else {
            out.push_str("\n\n");
        }
        out.push_str(&text);
        last = Some(group);
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    use cortadis_daemon_protocol::agent::{ExitInfo, ExitReason};
    use cortadis_daemon_protocol::paths::Paths;
    use std::sync::atomic::{AtomicU32, Ordering};

    use crate::config::Config;
    use crate::secrets::MemoryStore;

    static N: AtomicU32 = AtomicU32::new(0);

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>);
    impl SyncSink for Recorder {
        fn upload(&self, u: &Upload) -> Result<(), String> {
            self.0.lock().unwrap().push(u.info.id.clone());
            Ok(())
        }
    }
    impl SyncSink for Arc<Recorder> {
        fn upload(&self, u: &Upload) -> Result<(), String> {
            self.as_ref().upload(u)
        }
    }

    fn daemon() -> (Daemon, Tmp, Arc<Recorder>) {
        let dir = std::env::temp_dir().join(format!(
            "cdt-tr-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut d = Daemon::new(
            Paths::at(&dir),
            Config::default(),
            Box::new(MemoryStore::default()),
        );
        let rec = Arc::new(Recorder::default());
        d.transcripts = Transcripts::new(d.paths.transcripts_dir(), Arc::new(rec.clone()));
        (d, Tmp(dir), rec)
    }

    fn spec(name: &str) -> AgentSpec {
        let mut s = AgentSpec::new(name, "fake", "/tmp/x");
        s.env
            .insert("MY_SECRET_VALUE".into(), "hunter2-hunter2".into());
        s.env.insert("PLAIN".into(), "visible-value".into());
        s.env.insert("LISTED".into(), "listed-secret-1".into());
        s.secret_env = vec!["LISTED".into()];
        s
    }

    fn exit(name: &str, session: u64) -> Event {
        Event::SessionExited {
            name: name.into(),
            exit: ExitInfo {
                session,
                reason: ExitReason::Stopped,
                code: None,
                signal: None,
                at: 0,
            },
        }
    }

    /// One session: start, a prompt from an org member, output, a tool
    /// call, a turn, end.
    fn session(d: &Daemon, name: &str, session: u64) {
        observe(
            d,
            &Event::SessionStarted {
                name: name.into(),
                session,
                pid: 42,
            },
        );
        prompt(
            d,
            name,
            session,
            "do the thing",
            Origin::Org,
            Some("@bob".into()),
        );
        log_line(d, name, OutputStream::Daemon, "> do the thing");
        log_line(d, name, OutputStream::Thought, "thinking hard");
        log_line(d, name, OutputStream::Agent, "the answer is 42");
        tool(
            d,
            name,
            session,
            "t1".into(),
            Some("Read README.md".into()),
            Some("read".into()),
            Some("completed".into()),
        );
        observe(
            d,
            &Event::SessionTurnEnded {
                name: name.into(),
                session,
                stop_reason: "end_turn".into(),
                usage: None,
                item: None,
                turn: None,
            },
        );
        observe(d, &exit(name, session));
    }

    fn setup(d: &Daemon, name: &str) {
        configure(d, &spec(name));
    }

    fn get_all(d: &Daemon, name: &str, id: &str) -> Vec<Record> {
        let c = reader(d, name).unwrap();
        read_records(&d.transcripts.agent_dir(name), id, &c, 0, usize::MAX).unwrap()
    }

    fn ids(d: &Daemon, name: &str) -> Vec<String> {
        scan(&d.transcripts.agent_dir(name))
            .into_iter()
            .map(|s| s.meta.id)
            .collect()
    }

    #[test]
    fn records_written_and_read_back() {
        let (d, _t, _) = daemon();
        setup(&d, "a");
        session(&d, "a", 7);
        let id = ids(&d, "a").pop().unwrap();
        assert!(id.ends_with("-7"));
        let recs = get_all(&d, "a", &id);
        let kinds: Vec<String> = recs
            .iter()
            .map(|r| {
                serde_json::to_value(&r.entry).unwrap()["type"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "start",
                "prompt",
                "output",
                "output",
                "output",
                "tool",
                "turn_ended",
                "end"
            ]
        );
        assert!(recs.iter().enumerate().all(|(i, r)| r.seq == i as u64));
        assert_eq!(
            recs[1].entry,
            Entry::Prompt {
                text: "do the thing".into(),
                origin: Origin::Org,
                requested_by: Some("@bob".into())
            }
        );
        let m = scan(&d.transcripts.agent_dir("a")).pop().unwrap().meta;
        assert_eq!((m.turns, m.records, m.harness.as_str()), (1, 8, "fake"));
        assert!(m.ended_at.is_some());
    }

    #[test]
    fn raw_file_has_no_plaintext() {
        let (d, _t, _) = daemon();
        setup(&d, "a");
        session(&d, "a", 1);
        let dir = d.transcripts.agent_dir("a");
        let id = ids(&d, "a").pop().unwrap();
        let raw = std::fs::read(data_path(&dir, &id)).unwrap();
        let key = std::fs::read(dir.join("key")).unwrap();
        for needle in [
            "the answer is 42",
            "do the thing",
            "README",
            "end_turn",
            "@bob",
        ] {
            assert!(
                !raw.windows(needle.len()).any(|w| w == needle.as_bytes()),
                "{needle} in plaintext"
            );
        }
        // The agent key is sealed with the keychain key, not stored raw.
        assert_eq!(key.len(), NONCE + 32 + 16);
        // A record moved to another position does not decrypt.
        let c = reader(&d, "a").unwrap();
        let mut fr = frames(&data_path(&dir, &id)).unwrap();
        let first = fr.next().unwrap();
        assert!(unseal(&c, &record_aad(&id, 0), &first).is_some());
        assert!(unseal(&c, &record_aad(&id, 1), &first).is_none());
    }

    #[test]
    fn secrets_are_redacted() {
        let (d, _t, _) = daemon();
        setup(&d, "a");
        d.redact.add("harness-token-abcdef");
        observe(
            &d,
            &Event::SessionStarted {
                name: "a".into(),
                session: 1,
                pid: 1,
            },
        );
        prompt(
            &d,
            "a",
            1,
            "use hunter2-hunter2 and listed-secret-1",
            Origin::Owner,
            None,
        );
        log_line(
            &d,
            "a",
            OutputStream::Agent,
            "token harness-token-abcdef visible-value",
        );
        observe(&d, &exit("a", 1));
        let id = ids(&d, "a").pop().unwrap();
        let all = serde_json::to_string(&get_all(&d, "a", &id)).unwrap();
        for s in ["hunter2-hunter2", "listed-secret-1", "harness-token-abcdef"] {
            assert!(!all.contains(s), "{s} leaked: {all}");
        }
        assert!(all.contains("[redacted]") && all.contains("visible-value"));
    }

    #[test]
    fn retention_prunes_old_and_oversized() {
        let dir = std::env::temp_dir().join(format!("cdt-prune-{}", std::process::id()));
        let _t = Tmp(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        let now = 100 * DAY;
        let mk = |start: u64, session: u64, ended: u64, bytes: usize| {
            let id = format!("{start}-{session}");
            std::fs::write(data_path(&dir, &id), vec![0u8; bytes]).unwrap();
            save_meta(
                &dir,
                &Meta {
                    id: id.clone(),
                    session,
                    harness: "fake".into(),
                    started_at: start,
                    ended_at: Some(ended),
                    turns: 0,
                    records: 0,
                    synced: false,
                },
            );
            id
        };
        let old = mk(now - 40 * DAY, 1, now - 40 * DAY, 10);
        let mid = mk(now - 10 * DAY, 2, now - 10 * DAY, MB as usize);
        let new = mk(now - DAY, 3, now - DAY, MB as usize);
        let active = mk(now, 4, now, MB as usize);
        let s = Settings {
            keep_days: 30,
            max_mb: 2,
            ..Default::default()
        };
        assert_eq!(prune_dir(&dir, &s, Some(&active), now), 2);
        let left: Vec<String> = scan(&dir).into_iter().map(|s| s.meta.id).collect();
        assert_eq!(left, [new.clone(), active.clone()]);
        assert!(!meta_path(&dir, &old).exists() && !data_path(&dir, &mid).exists());
        // 0 means no limit.
        let s = Settings::default();
        assert_eq!(prune_dir(&dir, &s, None, now + 1000 * DAY), 0);
    }

    #[test]
    fn rm_wipes_transcripts_and_key() {
        let (d, _t, _) = daemon();
        setup(&d, "a");
        session(&d, "a", 1);
        let dir = d.transcripts.agent_dir("a");
        assert!(dir.join("key").exists());
        observe(&d, &Event::AgentRemoved { name: "a".into() });
        assert!(!dir.exists());
        assert!(d.transcripts.lock().agent_keys.is_empty());
    }

    #[test]
    fn sync_off_sends_nothing_on_sends_finished_sessions() {
        let (d, _t, rec) = daemon();
        setup(&d, "a");
        session(&d, "a", 1);
        session(&d, "a", 2);
        assert!(rec.0.lock().unwrap().is_empty());
        let mut s = spec("a");
        s.sync = SyncMode::On;
        configure(&d, &s);
        session(&d, "a", 3);
        let sent = rec.0.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].ends_with("-3"));
        let m = scan(&d.transcripts.agent_dir("a")).pop().unwrap().meta;
        assert!(m.synced);
    }

    #[test]
    fn export_formats() {
        let (d, _t, _) = daemon();
        setup(&d, "a");
        session(&d, "a", 5);
        let id = ids(&d, "a").pop().unwrap();
        let recs = get_all(&d, "a", &id);
        let info = info_for(&d.transcripts.shared, "a", &id).unwrap();
        let md = markdown("a", &info, &recs);
        assert!(md.starts_with("# a: session 5\n"), "{md}");
        assert!(
            md.contains("## Prompt (@bob, org)\n\n> do the thing"),
            "{md}"
        );
        assert!(md.contains("the answer is 42"));
        assert!(md.contains("- tool: Read README.md [read] completed"));
        assert!(md.contains("_turn ended: end_turn_"));
        assert!(md.contains("_session ended: stopped_"));
        assert!(md.is_ascii());
        assert_eq!(utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc(1_767_312_245), "2026-01-02 00:04:05 UTC");
    }

    #[test]
    fn unreadable_without_the_machine_key() {
        let (d, _t, _) = daemon();
        setup(&d, "a");
        session(&d, "a", 1);
        let id = ids(&d, "a").pop().unwrap();
        d.secrets.delete(KEY_ENTRY).unwrap();
        {
            let mut st = d.transcripts.lock();
            st.master = None;
            st.agent_keys.clear();
        }
        let t = &d.transcripts;
        assert!(agent_cipher(t, &mut t.lock(), d.secrets.as_ref(), "a", false).is_err());
        assert!(data_path(&t.agent_dir("a"), &id).exists());
    }

    fn restart(d: &mut Daemon) {
        d.transcripts = Transcripts::new(d.paths.transcripts_dir(), Arc::new(ServerSink));
        d.agents = crate::agents::Agents::load(&d.paths, &d.machine);
        boot(d);
    }

    fn add_agent(d: &mut Daemon, name: &str) {
        std::fs::create_dir_all(d.paths.agents_dir()).unwrap();
        let toml = toml::to_string(&spec(name)).unwrap();
        std::fs::write(d.paths.agent_spec(name), toml).unwrap();
        restart(d);
    }

    fn plain_log(d: &Daemon, file: &str, text: &str) -> PathBuf {
        let dir = d.paths.legacy_agent_logs_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(file), text).unwrap();
        dir.join(file)
    }

    #[test]
    fn session_log_reads_back_like_the_plaintext_log() {
        let (mut d, t, _) = daemon();
        add_agent(&mut d, "a");
        d.config.agent_log_max_bytes = 200;
        let mut old = crate::logging::RotatingFile::open(t.0.join("old.log"), 200, 1).unwrap();
        let entries = [
            "plain",
            "",
            "> two\nlines",
            "> ends in a newline\n",
            "carriage\r",
            "crlf\r\ninside",
        ];
        let mut blob = String::new();
        for i in 0..60 {
            let e = entries[i % entries.len()];
            old.write_line(e.as_bytes()).unwrap();
            crate::agents::session_log(&d, "a", None, OutputStream::Agent, e);
            blob.push_str(e);
            blob.push('\n');
            if i % 7 == 0 {
                restart(&mut d);
            }
            let all: Vec<String> = blob.lines().map(str::to_string).collect();
            let got = crate::agents::logs(&d, "a", None).unwrap().lines;
            assert!(
                all.ends_with(&got),
                "logs are a suffix of what was written: {got:?} vs {all:?}"
            );
            let bytes: usize = got.iter().map(|l| l.len() + 1).sum();
            assert!(bytes <= 200 + 64, "log view stays capped: {bytes}");
            let tail = crate::agents::logs(&d, "a", Some(3)).unwrap().lines;
            assert_eq!(tail, got[got.len().saturating_sub(3)..]);
        }
        let dir = d.transcripts.agent_dir("a");
        assert!(dir.join("history.tr").exists() && dir.join("history.tr.1").exists());
        assert!(!dir.join("session.log").exists());
    }

    #[test]
    fn session_log_survives_restart_torn_frame_and_rename() {
        let (mut d, _t, _) = daemon();
        add_agent(&mut d, "a");
        log_line(&d, "a", OutputStream::Agent, "one");
        let path = d.transcripts.agent_dir("a").join(HISTORY_FILE);
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(&[100, 0, 0, 0, 1, 2]).unwrap();
        restart(&mut d);
        log_line(&d, "a", OutputStream::Agent, "two");
        assert_eq!(log_lines(&d, "a"), ["one", "two"]);
        rename(&d, "a", "b");
        log_line(&d, "b", OutputStream::Agent, "three");
        assert_eq!(log_lines(&d, "b"), ["one", "two", "three"]);
        observe(&d, &Event::AgentRemoved { name: "b".into() });
        assert!(!d.transcripts.agent_dir("b").exists());
    }

    #[test]
    fn plaintext_log_waits_for_the_keychain() {
        struct Locked;
        impl SecretStore for Locked {
            fn kind(&self) -> &'static str {
                "locked"
            }
            fn get(&self, _: &str) -> Result<Option<String>, crate::secrets::SecretError> {
                Err(crate::secrets::SecretError("locked".into()))
            }
            fn set(&self, _: &str, _: &str) -> Result<(), crate::secrets::SecretError> {
                Err(crate::secrets::SecretError("locked".into()))
            }
            fn delete(&self, _: &str) -> Result<(), crate::secrets::SecretError> {
                Ok(())
            }
        }
        let (mut d, _t, _) = daemon();
        add_agent(&mut d, "a");
        let kept = plain_log(&d, "a.log", "old\n\nhunter2-hunter2\n");
        let rotated = plain_log(&d, "a.log.1", "older\n");
        let orphan = plain_log(&d, "gone.log", "orphan\n");
        let store = std::mem::replace(&mut d.secrets, Box::new(Locked));
        restart(&mut d);
        log_line(&d, "a", OutputStream::Agent, "lost");
        assert!(kept.exists() && rotated.exists() && orphan.exists());

        d.secrets = store;
        log_line(&d, "a", OutputStream::Agent, "new");
        assert_eq!(
            log_lines(&d, "a"),
            ["older", "old", "", "[redacted]", "new"]
        );
        assert!(kept.exists() && rotated.exists() && orphan.exists());
        assert!(d.transcripts.agent_dir("a").join(HISTORY_FILE).exists());
    }

    #[test]
    fn attach_replay_reads_joined_acp_updates_from_the_transcript() {
        let (d, _t, _) = daemon();
        setup(&d, "a");
        observe(
            &d,
            &Event::SessionStarted {
                name: "a".into(),
                session: 1,
                pid: 1,
            },
        );
        crate::attach::record(
            &d,
            "a",
            1,
            None,
            serde_json::json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ec"}}),
        );
        crate::attach::record(
            &d,
            "a",
            1,
            None,
            serde_json::json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ho"}}),
        );
        crate::attach::record(
            &d,
            "a",
            1,
            None,
            serde_json::json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "x"}),
        );
        let got = replay(&d, "a");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0]["content"]["text"], "echo");
        observe(&d, &exit("a", 1));
        let again = replay(&d, "a");
        assert_eq!(again[0]["content"]["text"], "echo");
        let id = ids(&d, "a").pop().unwrap();
        let recs = get_all(&d, "a", &id);
        assert!(
            recs.iter()
                .all(|r| !matches!(r.entry, Entry::Start { .. }) || r.seq == 0)
        );
        assert!(recs.iter().enumerate().all(|(i, r)| r.seq == i as u64));
    }
}
