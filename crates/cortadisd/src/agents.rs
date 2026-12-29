//! Agent lifecycle: specs on disk, sessions, restart policies, folder
//! holds, the running cap and its queue.
//!
//! All state sits behind one std mutex that is never held across an await.
//! Each running session has a supervisor task that owns the harness process.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cortadis_daemon_protocol::agent::{
    AgentInfo, AgentPatch, AgentSpec, AgentState, ExitInfo, ExitReason, LogsResult, RestartPolicy,
    RunParams, SessionInfo, SpecError, WorktreeMode,
};
use cortadis_daemon_protocol::events::{Event, OutputStream};
use cortadis_daemon_protocol::rpc::{RpcError, codes};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::daemon::Daemon;
use crate::harness;
use crate::logging::{RotatingFile, numbered};
use crate::sandbox;

pub struct Agents {
    inner: Mutex<Inner>,
    logs: Mutex<HashMap<String, RotatingFile>>,
}

#[derive(Default)]
struct Inner {
    map: BTreeMap<String, Entry>,
    queue: VecDeque<String>,
    shutting_down: bool,
}

struct Entry {
    spec: AgentSpec,
    machine: String,
    /// Running when the daemon last knew; restart policies use it on boot.
    was_running: bool,
    state: AgentState,
    session: Option<SessionInfo>,
    ctl: Option<mpsc::UnboundedSender<Ctl>>,
    rm_on_exit: bool,
    restarts: u32,
    shells: u32,
    last_exit: Option<ExitInfo>,
    pending_prompts: Vec<String>,
    waiters: Vec<oneshot::Sender<()>>,
    /// Bumped by owner actions to cancel a scheduled automatic restart.
    restart_gen: u64,
}

impl Entry {
    fn new(spec: AgentSpec, machine: String) -> Self {
        Self {
            spec,
            machine,
            was_running: false,
            state: AgentState::Created,
            session: None,
            ctl: None,
            rm_on_exit: false,
            restarts: 0,
            shells: 0,
            last_exit: None,
            pending_prompts: Vec::new(),
            waiters: Vec::new(),
            restart_gen: 0,
        }
    }

    fn info(&self) -> AgentInfo {
        AgentInfo {
            spec: self.spec.clone(),
            machine: self.machine.clone(),
            state: self.state,
            session: self.session.clone(),
            last_exit: self.last_exit.clone(),
            restarts: self.restarts,
            shells: self.shells,
        }
    }

    fn active(&self) -> bool {
        matches!(self.state, AgentState::Running | AgentState::Queued)
    }
}

enum Ctl {
    Prompt(String),
    Stop(ExitReason),
}

#[derive(Serialize, Deserialize)]
struct Persisted {
    machine: String,
    #[serde(default)]
    was_running: bool,
}

// Errors.

fn err(code: i32, msg: impl Into<String>) -> RpcError {
    RpcError::new(code, msg)
}

pub fn spec_err(e: SpecError) -> RpcError {
    RpcError::new(codes::INVALID_SPEC, e.to_string())
        .with_data(serde_json::to_value(&e).unwrap_or_default())
}

fn not_found(name: &str) -> RpcError {
    err(codes::NOT_FOUND, format!("no agent named {name:?}"))
}

fn internal(e: impl std::fmt::Display) -> RpcError {
    err(codes::INTERNAL_ERROR, e.to_string())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Agents {
    /// Read agent specs and saved state from disk.
    pub fn load(d_paths: &cortadis_daemon_protocol::paths::Paths, machine: &str) -> Self {
        let mut inner = Inner::default();
        let state: BTreeMap<String, Persisted> =
            std::fs::read_to_string(d_paths.state_dir().join("agents.json"))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
        if let Ok(rd) = std::fs::read_dir(d_paths.agents_dir()) {
            for ent in rd.flatten() {
                let path = ent.path();
                if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                    continue;
                }
                match load_spec(&path) {
                    Ok(spec) => {
                        let mut e = Entry::new(spec.clone(), machine.to_string());
                        if let Some(p) = state.get(&spec.name) {
                            e.machine = p.machine.clone();
                            e.was_running = p.was_running;
                        }
                        inner.map.insert(spec.name.clone(), e);
                    }
                    Err(msg) => log::warn!("skipping {}: {msg}", path.display()),
                }
            }
        }
        Self {
            inner: Mutex::new(inner),
            logs: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn info(&self, name: &str) -> Result<AgentInfo, RpcError> {
        self.lock()
            .map
            .get(name)
            .map(Entry::info)
            .ok_or_else(|| not_found(name))
    }

    pub fn list(&self, all: bool) -> Vec<AgentInfo> {
        self.lock()
            .map
            .values()
            .filter(|e| all || e.active())
            .map(Entry::info)
            .collect()
    }

    /// (total, running, queued)
    pub fn counts(&self) -> (u32, u32, u32) {
        let g = self.lock();
        let running = g
            .map
            .values()
            .filter(|e| e.state == AgentState::Running)
            .count();
        (g.map.len() as u32, running as u32, g.queue.len() as u32)
    }

    /// Spec and workdir for `agent.exec`, plus the running session's workdir if any.
    pub fn exec_target(&self, d: &Daemon, name: &str) -> Result<(AgentSpec, String), RpcError> {
        let g = self.lock();
        let e = g.map.get(name).ok_or_else(|| not_found(name))?;
        let workdir = match &e.session {
            Some(s) => s.workdir.clone(),
            None => resolve_workdir(d, &e.spec)?,
        };
        Ok((e.spec.clone(), workdir))
    }

    pub fn shell_delta(&self, d: &Daemon, name: &str, delta: i32) {
        let info = {
            let mut g = self.lock();
            let Some(e) = g.map.get_mut(name) else { return };
            e.shells = e.shells.saturating_add_signed(delta);
            e.info()
        };
        d.emit(Event::AgentUpdated { agent: info });
    }
}

fn load_spec(path: &Path) -> Result<AgentSpec, String> {
    let s = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let spec: AgentSpec = toml::from_str(&s).map_err(|e| e.to_string())?;
    spec.validate().map_err(|e| e.to_string())?;
    if path.file_stem().and_then(|s| s.to_str()) != Some(spec.name.as_str()) {
        return Err(format!(
            "file name does not match agent name {:?}",
            spec.name
        ));
    }
    Ok(spec)
}

// Disk.

fn spec_path(d: &Daemon, name: &str) -> PathBuf {
    d.paths.agents_dir().join(format!("{name}.toml"))
}

fn log_path(d: &Daemon, name: &str) -> PathBuf {
    d.paths
        .logs_dir()
        .join("agents")
        .join(format!("{name}.log"))
}

/// Write via a temp file and rename, user-only (env values may be private).
fn write_private(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let mut f = o.open(&tmp)?;
        std::io::Write::write_all(&mut f, contents.as_bytes())?;
    }
    std::fs::rename(tmp, path)
}

fn save_spec(d: &Daemon, spec: &AgentSpec) -> Result<(), RpcError> {
    let s = toml::to_string(spec).map_err(internal)?;
    write_private(&spec_path(d, &spec.name), &s).map_err(internal)
}

fn persist(d: &Daemon, g: &Inner) {
    let state: BTreeMap<&str, Persisted> = g
        .map
        .iter()
        .map(|(k, e)| {
            (
                k.as_str(),
                Persisted {
                    machine: e.machine.clone(),
                    was_running: e.was_running,
                },
            )
        })
        .collect();
    let s = serde_json::to_string_pretty(&state).unwrap_or_default();
    if let Err(e) = write_private(&d.paths.state_dir().join("agents.json"), &s) {
        log::error!("saving agent state: {e}");
    }
}

/// Append a line to the agent's session log and publish it.
pub fn session_log(d: &Daemon, name: &str, session: Option<u64>, stream: OutputStream, line: &str) {
    {
        let mut logs = d.agents.logs.lock().unwrap_or_else(|e| e.into_inner());
        if !logs.contains_key(name) {
            let path = log_path(d, name);
            let _ = std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")));
            match RotatingFile::open(path, d.config.agent_log_max_bytes, 1) {
                Ok(f) => {
                    logs.insert(name.to_string(), f);
                }
                Err(e) => log::error!("agent log for {name}: {e}"),
            }
        }
        if let Some(f) = logs.get_mut(name) {
            let _ = f.write_line(line.as_bytes());
        }
    }
    d.emit(Event::SessionOutput {
        name: name.to_string(),
        session,
        stream,
        line: line.to_string(),
    });
}

fn daemon_line(d: &Daemon, name: &str, session: Option<u64>, msg: &str) {
    session_log(d, name, session, OutputStream::Daemon, &format!("-- {msg}"));
}

// Checks that need the machine.

fn check_local(d: &Daemon, spec: &AgentSpec) -> Result<(), RpcError> {
    if harness::command(&d.config, &spec.harness).is_none() {
        return Err(spec_err(SpecError::new(
            "harness",
            format!(
                "unknown harness {:?}; known: {}",
                spec.harness,
                harness::known(&d.config).join(", ")
            ),
        )));
    }
    if !Path::new(&spec.dir).is_dir() {
        return Err(spec_err(SpecError::new(
            "dir",
            format!("{} is not a folder on this machine", spec.dir),
        )));
    }
    for m in &spec.mounts {
        if !Path::new(&m.path).exists() {
            return Err(spec_err(SpecError::new(
                "mounts",
                format!("{} does not exist", m.path),
            )));
        }
    }
    Ok(())
}

fn validate_all(d: &Daemon, spec: &AgentSpec) -> Result<(), RpcError> {
    spec.validate().map_err(spec_err)?;
    check_local(d, spec)
}

/// Where the harness runs: `dir`, or the agent's own git worktree.
fn resolve_workdir(d: &Daemon, spec: &AgentSpec) -> Result<String, RpcError> {
    let dir = std::fs::canonicalize(&spec.dir)
        .map_err(|e| spec_err(SpecError::new("dir", format!("{}: {e}", spec.dir))))?;
    if spec.worktree == WorktreeMode::Off {
        return Ok(dir.display().to_string());
    }
    let wt = d.paths.root.join("worktrees").join(&spec.name);
    if !wt.join(".git").exists() {
        let wt_err = |m: String| spec_err(SpecError::new("worktree", m));
        std::fs::create_dir_all(wt.parent().unwrap_or(Path::new("."))).map_err(internal)?;
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .stdin(Stdio::null())
                .output()
        };
        let _ = git(&["worktree", "prune"]);
        let branch = format!("cortadis/{}", spec.name);
        let exists = git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .map(|o| o.status.success())
        .unwrap_or(false);
        let wt_s = wt.display().to_string();
        let out = if exists {
            git(&["worktree", "add", &wt_s, &branch])
        } else {
            git(&["worktree", "add", "-b", &branch, &wt_s])
        }
        .map_err(|e| wt_err(format!("running git: {e}")))?;
        if !out.status.success() {
            return Err(wt_err(format!(
                "cannot create a git worktree of {}: {}",
                dir.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
    }
    let wt = std::fs::canonicalize(&wt).map_err(internal)?;
    Ok(wt.display().to_string())
}

fn overlaps(a: &str, b: &str) -> bool {
    let (a, b) = (Path::new(a), Path::new(b));
    a.starts_with(b) || b.starts_with(a)
}

// Methods.

pub fn create(d: &Arc<Daemon>, spec: AgentSpec) -> Result<AgentInfo, RpcError> {
    validate_all(d, &spec)?;
    let info = {
        let mut g = d.agents.lock();
        if g.map.contains_key(&spec.name) {
            return Err(err(
                codes::ALREADY_EXISTS,
                format!("an agent named {:?} already exists", spec.name),
            ));
        }
        save_spec(d, &spec)?;
        let e = Entry::new(spec.clone(), d.machine.clone());
        let info = e.info();
        g.map.insert(spec.name.clone(), e);
        persist(d, &g);
        info
    };
    log::info!("agent {} created", spec.name);
    d.emit(Event::AgentCreated {
        agent: info.clone(),
    });
    Ok(info)
}

pub fn update(d: &Arc<Daemon>, name: &str, patch: &AgentPatch) -> Result<AgentInfo, RpcError> {
    let info = {
        let mut g = d.agents.lock();
        let e = g.map.get(name).ok_or_else(|| not_found(name))?;
        let new = e.spec.apply(patch);
        validate_all(d, &new)?;
        if new.name != name {
            if g.map.contains_key(&new.name) {
                return Err(err(
                    codes::ALREADY_EXISTS,
                    format!("an agent named {:?} already exists", new.name),
                ));
            }
            if e.active() {
                return Err(err(
                    codes::CONFLICT,
                    format!("stop {name} before renaming it"),
                ));
            }
        }
        save_spec(d, &new)?;
        let mut e = g.map.remove(name).expect("checked above");
        if new.name != name {
            let _ = std::fs::remove_file(spec_path(d, name));
            d.agents
                .logs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(name);
            let _ = std::fs::rename(log_path(d, name), log_path(d, &new.name));
        }
        e.spec = new;
        let info = e.info();
        g.map.insert(info.spec.name.clone(), e);
        persist(d, &g);
        info
    };
    d.emit(Event::AgentUpdated {
        agent: info.clone(),
    });
    Ok(info)
}

pub fn join(d: &Arc<Daemon>, name: &str, room: &str) -> Result<AgentInfo, RpcError> {
    let mut rooms = d.agents.info(name)?.spec.rooms;
    if !rooms.iter().any(|r| r == room) {
        rooms.push(room.to_string());
    }
    update(
        d,
        name,
        &AgentPatch {
            rooms: Some(rooms),
            ..Default::default()
        },
    )
}

pub fn leave(d: &Arc<Daemon>, name: &str, room: &str) -> Result<AgentInfo, RpcError> {
    let mut rooms = d.agents.info(name)?.spec.rooms;
    let before = rooms.len();
    rooms.retain(|r| r != room);
    if rooms.len() == before {
        return Err(err(codes::NOT_FOUND, format!("{name} is not in {room}")));
    }
    update(
        d,
        name,
        &AgentPatch {
            rooms: Some(rooms),
            ..Default::default()
        },
    )
}

pub fn move_to(d: &Arc<Daemon>, name: &str, to: &str) -> Result<AgentInfo, RpcError> {
    if to.is_empty() || to.chars().any(char::is_whitespace) {
        return Err(err(
            codes::INVALID_PARAMS,
            "machine name must be non-empty with no spaces",
        ));
    }
    let info = {
        let mut g = d.agents.lock();
        let e = g.map.get_mut(name).ok_or_else(|| not_found(name))?;
        if e.active() {
            return Err(err(
                codes::CONFLICT,
                format!("stop {name} before moving it"),
            ));
        }
        e.machine = to.to_string();
        e.was_running = false;
        let info = e.info();
        persist(d, &g);
        info
    };
    log::info!("agent {name} moved to machine {to}");
    d.emit(Event::AgentUpdated {
        agent: info.clone(),
    });
    Ok(info)
}

pub fn run(d: &Arc<Daemon>, p: RunParams) -> Result<AgentInfo, RpcError> {
    let created = match p.spec {
        Some(spec) => {
            if spec.name != p.name {
                return Err(err(codes::INVALID_PARAMS, "spec.name must match name"));
            }
            create(d, spec)?;
            true
        }
        None => false,
    };
    let res = {
        let mut g = d.agents.lock();
        let e = g.map.get_mut(&p.name).ok_or_else(|| not_found(&p.name))?;
        if e.active() {
            Err(err(
                codes::CONFLICT,
                format!("{} is already {}", p.name, state_word(e.state)),
            ))
        } else {
            e.rm_on_exit = p.rm;
            e.restarts = 0;
            e.restart_gen += 1;
            e.pending_prompts.extend(p.prompt);
            start(d, &mut g, &p.name, p.queue)
        }
    };
    if let Err(e) = res {
        if created {
            let _ = remove_now(d, &p.name);
        } else if let Some(en) = d.agents.lock().map.get_mut(&p.name)
            && !en.active()
        {
            en.pending_prompts.clear();
        }
        return Err(e);
    }
    d.agents.info(&p.name)
}

pub fn prompt(
    d: &Arc<Daemon>,
    name: &str,
    text: String,
    queue: bool,
) -> Result<AgentInfo, RpcError> {
    {
        let mut g = d.agents.lock();
        let e = g.map.get_mut(name).ok_or_else(|| not_found(name))?;
        match e.state {
            AgentState::Running => {
                if let Some(ctl) = &e.ctl {
                    let _ = ctl.send(Ctl::Prompt(text));
                }
            }
            AgentState::Queued => e.pending_prompts.push(text),
            _ => {
                e.pending_prompts.push(text);
                e.restart_gen += 1;
                if let Err(err) = start(d, &mut g, name, queue) {
                    if let Some(e) = g.map.get_mut(name) {
                        e.pending_prompts.clear();
                    }
                    return Err(err);
                }
            }
        }
    }
    d.agents.info(name)
}

pub async fn stop(d: &Arc<Daemon>, name: &str) -> Result<AgentInfo, RpcError> {
    let wait = {
        let mut g = d.agents.lock();
        let e = g.map.get_mut(name).ok_or_else(|| not_found(name))?;
        e.restart_gen += 1;
        e.was_running = false;
        match e.state {
            AgentState::Running => Some(request_stop(e, ExitReason::Stopped)),
            AgentState::Queued => {
                e.state = AgentState::Stopped;
                e.pending_prompts.clear();
                g.queue.retain(|n| n != name);
                persist(d, &g);
                None
            }
            _ => {
                persist(d, &g);
                None
            }
        }
    };
    if let Some(rx) = wait {
        let _ = rx.await;
    }
    let info = d.agents.info(name)?;
    d.emit(Event::AgentUpdated {
        agent: info.clone(),
    });
    Ok(info)
}

pub async fn restart(d: &Arc<Daemon>, name: &str) -> Result<AgentInfo, RpcError> {
    stop(d, name).await?;
    run(
        d,
        RunParams {
            name: name.to_string(),
            ..Default::default()
        },
    )
}

pub async fn rm(d: &Arc<Daemon>, name: &str) -> Result<(), RpcError> {
    let wait = {
        let mut g = d.agents.lock();
        let e = g.map.get_mut(name).ok_or_else(|| not_found(name))?;
        e.restart_gen += 1;
        if e.state == AgentState::Running {
            e.rm_on_exit = true;
            Some(request_stop(e, ExitReason::Stopped))
        } else {
            g.queue.retain(|n| n != name);
            None
        }
    };
    match wait {
        Some(rx) => {
            let _ = rx.await;
            Ok(())
        }
        None => remove_now(d, name),
    }
}

fn remove_now(d: &Arc<Daemon>, name: &str) -> Result<(), RpcError> {
    {
        let mut g = d.agents.lock();
        g.map.remove(name).ok_or_else(|| not_found(name))?;
        g.queue.retain(|n| n != name);
        persist(d, &g);
    }
    let _ = std::fs::remove_file(spec_path(d, name));
    d.agents
        .logs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(name);
    let lp = log_path(d, name);
    let _ = std::fs::remove_file(numbered(&lp, 1));
    let _ = std::fs::remove_file(lp);
    log::info!("agent {name} removed");
    d.emit(Event::AgentRemoved {
        name: name.to_string(),
    });
    Ok(())
}

pub fn logs(d: &Daemon, name: &str, tail: Option<u32>) -> Result<LogsResult, RpcError> {
    d.agents.info(name)?;
    let text = std::fs::read_to_string(log_path(d, name)).unwrap_or_default();
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    if let Some(n) = tail {
        let n = n as usize;
        if lines.len() > n {
            lines.drain(..lines.len() - n);
        }
    }
    Ok(LogsResult {
        lines,
        subscription: None,
    })
}

fn state_word(s: AgentState) -> &'static str {
    match s {
        AgentState::Created => "created",
        AgentState::Queued => "queued",
        AgentState::Running => "running",
        AgentState::Stopped => "stopped",
        AgentState::Exited => "exited",
    }
}

fn request_stop(e: &mut Entry, reason: ExitReason) -> oneshot::Receiver<()> {
    let (tx, rx) = oneshot::channel();
    e.waiters.push(tx);
    if let Some(ctl) = &e.ctl {
        let _ = ctl.send(Ctl::Stop(reason));
    }
    rx
}

/// Start a session now, or queue it if at the cap and `queue` is set.
fn start(d: &Arc<Daemon>, g: &mut Inner, name: &str, queue: bool) -> Result<(), RpcError> {
    if g.shutting_down {
        return Err(err(codes::CONFLICT, "the daemon is shutting down"));
    }
    let e = g.map.get(name).ok_or_else(|| not_found(name))?;
    if e.machine != d.machine {
        return Err(err(
            codes::WRONG_MACHINE,
            format!(
                "{name} is bound to machine {:?}, this is {:?}; move it with `cortadis agent move {name} --to {}`",
                e.machine, d.machine, d.machine
            ),
        ));
    }
    check_local(d, &e.spec)?;
    let workdir = resolve_workdir(d, &e.spec)?;
    if let Some((other, _)) = g.map.iter().find(|(n, o)| {
        n.as_str() != name
            && o.session
                .as_ref()
                .is_some_and(|s| overlaps(&s.workdir, &workdir))
    }) {
        return Err(err(
            codes::CONFLICT,
            format!(
                "folder {workdir} is held by running agent {other}; stop it or use --worktree auto"
            ),
        ));
    }
    let running = g
        .map
        .values()
        .filter(|e| e.state == AgentState::Running)
        .count() as u32;
    let max = d.config.max_running();
    if running >= max {
        if !queue {
            return Err(err(
                codes::AT_CAPACITY,
                format!("at capacity: {running} of {max} agents running; stop one or pass --queue"),
            ));
        }
        let e = g.map.get_mut(name).expect("checked above");
        e.state = AgentState::Queued;
        e.was_running = true;
        let info = e.info();
        if !g.queue.iter().any(|n| n == name) {
            g.queue.push_back(name.to_string());
        }
        persist(d, g);
        d.emit(Event::AgentUpdated { agent: info });
        return Ok(());
    }
    spawn_session(d, g, name, workdir)
}

fn spawn_session(
    d: &Arc<Daemon>,
    g: &mut Inner,
    name: &str,
    workdir: String,
) -> Result<(), RpcError> {
    let e = g.map.get_mut(name).expect("caller checked");
    let argv = harness::command(&d.config, &e.spec.harness).ok_or_else(|| {
        spec_err(SpecError::new(
            "harness",
            format!("unknown harness {:?}", e.spec.harness),
        ))
    })?;
    let session = d.next_id();
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    sandbox::apply(&e.spec, &workdir, &mut cmd);
    cmd.env("CORTADIS_SESSION", session.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            RpcError::new(
                codes::HARNESS_NOT_INSTALLED,
                format!(
                    "harness {} is not installed: command {:?} not found",
                    e.spec.harness, argv[0]
                ),
            )
        } else {
            internal(format!("starting {}: {err}", argv[0]))
        }
    })?;
    let pid = child.id().unwrap_or(0);
    let (tx, rx) = mpsc::unbounded_channel();
    for p in e.pending_prompts.drain(..) {
        let _ = tx.send(Ctl::Prompt(p));
    }
    e.state = AgentState::Running;
    e.was_running = true;
    e.ctl = Some(tx);
    e.session = Some(SessionInfo {
        id: session,
        pid,
        started_at: now_unix(),
        workdir: workdir.clone(),
    });
    let info = e.info();
    let limits = (e.spec.idle_timeout_secs, e.spec.limits.wall_time_secs);
    g.queue.retain(|n| n != name);
    persist(d, g);
    log::info!("agent {name}: session {session} started, pid {pid}");
    daemon_line(
        d,
        name,
        Some(session),
        &format!("session {session} started (pid {pid}) in {workdir}"),
    );
    d.emit(Event::SessionStarted {
        name: name.to_string(),
        session,
        pid,
    });
    d.emit(Event::AgentUpdated { agent: info });
    tokio::spawn(supervise(
        d.clone(),
        name.to_string(),
        session,
        child,
        rx,
        limits,
    ));
    Ok(())
}

async fn sleep_opt(t: Option<Instant>) {
    match t {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

async fn supervise(
    d: Arc<Daemon>,
    name: String,
    session: u64,
    mut child: Child,
    mut ctl: mpsc::UnboundedReceiver<Ctl>,
    (idle_secs, wall_secs): (u64, u64),
) {
    let (line_tx, mut lines) = mpsc::channel::<(OutputStream, String)>(64);
    if let Some(out) = child.stdout.take() {
        tokio::spawn(read_lines(out, OutputStream::Stdout, line_tx.clone()));
    }
    if let Some(err) = child.stderr.take() {
        tokio::spawn(read_lines(err, OutputStream::Stderr, line_tx.clone()));
    }
    drop(line_tx);
    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();
    if let Some(mut stdin) = child.stdin.take() {
        tokio::spawn(async move {
            while let Some(s) = stdin_rx.recv().await {
                if stdin.write_all(s.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
    }

    let idle = (idle_secs > 0).then(|| Duration::from_secs(idle_secs));
    let mut idle_at = idle.map(|i| Instant::now() + i);
    let wall_at = (wall_secs > 0).then(|| Instant::now() + Duration::from_secs(wall_secs));
    let grace = Duration::from_millis(d.config.stop_grace_ms);
    let mut kill_at: Option<Instant> = None;
    let mut reason: Option<ExitReason> = None;

    let status = loop {
        tokio::select! {
            st = child.wait() => break st,
            Some((stream, line)) = lines.recv() => {
                session_log(&d, &name, Some(session), stream, &line);
                idle_at = idle.map(|i| Instant::now() + i);
            }
            Some(c) = ctl.recv() => match c {
                Ctl::Prompt(text) => {
                    session_log(&d, &name, Some(session), OutputStream::Daemon, &format!("> {text}"));
                    let _ = stdin_tx.send(harness::prompt_line(&text));
                    idle_at = idle.map(|i| Instant::now() + i);
                }
                Ctl::Stop(r) => {
                    if reason.is_none() {
                        reason = Some(r);
                        terminate(&mut child, false);
                        kill_at = Some(Instant::now() + grace);
                    }
                }
            },
            _ = sleep_opt(idle_at), if reason.is_none() => {
                reason = Some(ExitReason::IdleTimeout);
                terminate(&mut child, false);
                kill_at = Some(Instant::now() + grace);
            }
            _ = sleep_opt(wall_at), if reason.is_none() => {
                reason = Some(ExitReason::WallTime);
                terminate(&mut child, false);
                kill_at = Some(Instant::now() + grace);
            }
            _ = sleep_opt(kill_at) => {
                terminate(&mut child, true);
                kill_at = None;
            }
        }
    };
    drop(stdin_tx);
    // Output still in the pipes.
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        while let Some((stream, line)) = lines.recv().await {
            session_log(&d, &name, Some(session), stream, &line);
        }
    })
    .await;

    let (code, signal) = match &status {
        Ok(st) => (st.code(), exit_signal(st)),
        Err(_) => (None, None),
    };
    let reason = reason.unwrap_or(if code == Some(0) {
        ExitReason::Exited
    } else {
        ExitReason::Crashed
    });
    finish(
        &d,
        &name,
        ExitInfo {
            session,
            reason,
            code,
            signal,
            at: now_unix(),
        },
    );
}

#[cfg(unix)]
fn exit_signal(st: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    st.signal()
}

#[cfg(not(unix))]
fn exit_signal(_st: &std::process::ExitStatus) -> Option<i32> {
    None
}

/// SIGTERM (or SIGKILL with `force`) to the harness's process group.
#[cfg(unix)]
fn terminate(child: &mut Child, force: bool) {
    if let Some(pid) = child.id() {
        let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
        // SAFETY: kill(2) on the group we created for this child.
        unsafe { libc::kill(-(pid as i32), sig) };
    }
}

#[cfg(not(unix))]
fn terminate(child: &mut Child, _force: bool) {
    let _ = child.start_kill();
}

async fn read_lines<R: AsyncRead + Unpin>(
    r: R,
    stream: OutputStream,
    tx: mpsc::Sender<(OutputStream, String)>,
) {
    let mut lines = BufReader::new(r).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if tx.send((stream, line)).await.is_err() {
            break;
        }
    }
}

fn finish(d: &Arc<Daemon>, name: &str, exit: ExitInfo) {
    let remove;
    let mut restart_in: Option<(Duration, u64)> = None;
    let info = {
        let mut g = d.agents.lock();
        let shutting_down = g.shutting_down;
        let Some(e) = g.map.get_mut(name) else { return };
        if e.session.as_ref().map(|s| s.id) != Some(exit.session) {
            return;
        }
        e.session = None;
        e.ctl = None;
        e.state = match exit.reason {
            ExitReason::Exited | ExitReason::Crashed => AgentState::Exited,
            _ => AgentState::Stopped,
        };
        let should_restart = !shutting_down
            && !e.rm_on_exit
            && matches!(
                (e.spec.restart, exit.reason),
                (RestartPolicy::OnFailure, ExitReason::Crashed)
                    | (
                        RestartPolicy::UnlessStopped,
                        ExitReason::Exited | ExitReason::Crashed
                    )
            );
        e.was_running = should_restart || exit.reason == ExitReason::DaemonShutdown;
        if should_restart {
            e.restarts += 1;
            let shift = (e.restarts - 1).min(16);
            let delay = d
                .config
                .restart_backoff_ms
                .saturating_mul(1 << shift)
                .min(d.config.restart_backoff_max_ms);
            restart_in = Some((Duration::from_millis(delay), e.restart_gen));
        }
        e.last_exit = Some(exit.clone());
        remove = e.rm_on_exit;
        for w in e.waiters.drain(..) {
            let _ = w.send(());
        }
        let info = e.info();
        persist(d, &g);
        info
    };
    let what = match exit.reason {
        ExitReason::Exited => "exited".to_string(),
        ExitReason::Crashed => match (exit.code, exit.signal) {
            (Some(c), _) => format!("crashed with status {c}"),
            (_, Some(s)) => format!("killed by signal {s}"),
            _ => "crashed".into(),
        },
        ExitReason::Stopped => "stopped".into(),
        ExitReason::IdleTimeout => "idle timeout".into(),
        ExitReason::WallTime => "wall time limit".into(),
        ExitReason::DaemonShutdown => "daemon shutting down".into(),
    };
    log::info!("agent {name}: session {} {what}", exit.session);
    daemon_line(
        d,
        name,
        Some(exit.session),
        &format!("session {} {what}", exit.session),
    );
    d.emit(Event::SessionExited {
        name: name.to_string(),
        exit,
    });
    d.emit(Event::AgentUpdated { agent: info });
    if remove {
        let _ = remove_now(d, name);
    }
    if let Some((delay, generation)) = restart_in {
        let d = d.clone();
        let name = name.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let mut g = d.agents.lock();
            let ok = g
                .map
                .get(&name)
                .is_some_and(|e| e.restart_gen == generation && !e.active());
            if ok {
                daemon_line(&d, &name, None, "restarting (restart policy)");
                if let Err(e) = start(&d, &mut g, &name, true) {
                    log::warn!("agent {name}: restart failed: {}", e.message);
                    daemon_line(&d, &name, None, &format!("restart failed: {}", e.message));
                }
            }
        });
    }
    drain_queue(d);
}

/// Start queued agents while there is room.
fn drain_queue(d: &Arc<Daemon>) {
    let mut g = d.agents.lock();
    let max = d.config.max_running();
    loop {
        let running = g
            .map
            .values()
            .filter(|e| e.state == AgentState::Running)
            .count() as u32;
        if running >= max {
            break;
        }
        let Some(name) = g.queue.pop_front() else {
            break;
        };
        let Some(e) = g.map.get_mut(&name) else {
            continue;
        };
        if e.state != AgentState::Queued {
            continue;
        }
        e.state = AgentState::Created;
        if let Err(err) = start(d, &mut g, &name, false) {
            log::warn!("agent {name}: queued start failed: {}", err.message);
            daemon_line(
                d,
                &name,
                None,
                &format!("queued start failed: {}", err.message),
            );
            if let Some(e) = g.map.get_mut(&name) {
                e.state = AgentState::Stopped;
                e.was_running = false;
                e.pending_prompts.clear();
                let info = e.info();
                d.emit(Event::AgentUpdated { agent: info });
            }
            persist(d, &g);
        }
    }
}

/// On daemon start: bring back agents that were running, per restart policy.
pub fn boot(d: &Arc<Daemon>) {
    let mut g = d.agents.lock();
    let names: Vec<String> = g
        .map
        .iter()
        .filter(|(_, e)| e.was_running && e.machine == d.machine)
        .map(|(n, _)| n.clone())
        .collect();
    for name in names {
        let policy = g.map[&name].spec.restart;
        if policy == RestartPolicy::No {
            if let Some(e) = g.map.get_mut(&name) {
                e.was_running = false;
            }
            continue;
        }
        log::info!("agent {name}: starting on boot (restart {policy})");
        if let Err(e) = start(d, &mut g, &name, true) {
            log::warn!("agent {name}: start on boot failed: {}", e.message);
        }
    }
    persist(d, &g);
}

/// Stop every session, keeping `was_running` so policies bring them back.
pub async fn shutdown(d: &Arc<Daemon>) {
    let waits: Vec<_> = {
        let mut g = d.agents.lock();
        g.shutting_down = true;
        g.map
            .values_mut()
            .filter(|e| e.state == AgentState::Running)
            .map(|e| request_stop(e, ExitReason::DaemonShutdown))
            .collect()
    };
    let grace = Duration::from_millis(d.config.stop_grace_ms) + Duration::from_secs(2);
    let _ = tokio::time::timeout(grace, async {
        for w in waits {
            let _ = w.await;
        }
    })
    .await;
}
