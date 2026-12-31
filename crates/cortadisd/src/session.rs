//! One agent session over ACP: `initialize`, then `session/resume`,
//! `session/load` or `session/new` (cwd = the agent's workdir), then one
//! `session/prompt` turn at a time. `session/update` notifications become
//! session log lines and SessionOutput events; `session/request_permission`
//! becomes a permission or plan decision and `elicitation/create` question
//! decisions (see `ask`); `agent.cancel` sends `session/cancel`.
//!
//! The supervisor task owns the harness process and is the only writer of
//! its session's runtime fields.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use agent_client_protocol_schema::ProtocolVersion;
use agent_client_protocol_schema::v1 as acp;
use cortadis_daemon_protocol::agent::{DecisionPolicy, ExitInfo, ExitReason, Origin, Permissions};
use cortadis_daemon_protocol::decision::{
    Decision, DecisionAnswer, DecisionContext, DecisionKind, DecisionOption,
};
use cortadis_daemon_protocol::events::{Event, OutputStream};
use cortadis_daemon_protocol::harness::Usage;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Child;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::acp::{Incoming, Peer, Reply, method};
use crate::agents::{self, Ctl, Prompt, WorkItem, now_unix, session_log};
use crate::daemon::Daemon;
use crate::decisions;
use crate::harness;
use crate::modes::{self, Offer};

pub struct Start {
    pub name: String,
    pub session: u64,
    pub workdir: String,
    /// Harness session to resume, if any.
    pub resume: Option<String>,
    pub supported: Option<String>,
    pub harness: String,
    pub decisions: DecisionPolicy,
    pub permissions: Permissions,
    pub idle_secs: u64,
    pub wall_secs: u64,
    /// How long the harness gets to answer `initialize` and open its
    /// session (longer for tier 2, whose first start builds an image).
    pub setup_secs: u64,
    /// Kept until the session ends (the allowlist proxy).
    pub sandbox: crate::sandbox::Guard,
    /// The folder's git settings when a sandboxed session started.
    pub git_before: Option<Vec<String>>,
    /// The session's Cortadis tools (the local MCP proxy); the secret stops
    /// working when the session ends.
    pub mcp: Option<crate::mcp::Registration>,
}

/// A prompt waiting for its turn.
struct Queued {
    p: Prompt,
    /// ACP content blocks from an attached driver; empty: just the text.
    blocks: Vec<Value>,
    /// The id `agent.send` returned.
    turn: Option<u64>,
}

enum Phase {
    Init,
    /// Opening; `resuming` is the harness session we asked to resume.
    Opening {
        resuming: Option<String>,
        load: bool,
    },
    /// Setting the permission mode `mode` before the first prompt.
    Mode {
        sid: String,
        resumed: bool,
        mode: String,
    },
    Ready {
        sid: String,
    },
}

/// Joins streamed text chunks into lines per stream.
#[derive(Default)]
struct Lines {
    stream: Option<OutputStream>,
    buf: String,
}

impl Lines {
    fn push(&mut self, d: &Daemon, s: &Start, stream: OutputStream, text: &str) {
        if self.stream != Some(stream) {
            self.flush(d, s);
            self.stream = Some(stream);
        }
        self.buf.push_str(text);
        let mut complete = false;
        while let Some(i) = self.buf.find('\n') {
            let line: String = self.buf.drain(..=i).collect();
            session_log(
                d,
                &s.name,
                Some(s.session),
                stream,
                line.trim_end_matches(['\n', '\r']),
            );
            complete = true;
        }
        // Live text for watchers; the log gets the whole line later.
        let tail = if complete { self.buf.as_str() } else { text };
        if !tail.is_empty() {
            agents::session_partial(d, &s.name, Some(s.session), stream, tail);
        }
    }

    fn flush(&mut self, d: &Daemon, s: &Start) {
        if let Some(stream) = self.stream
            && !self.buf.is_empty()
        {
            let line = std::mem::take(&mut self.buf);
            session_log(d, &s.name, Some(s.session), stream, &line);
        }
    }
}

async fn opt_reply(rx: &mut Option<oneshot::Receiver<Reply>>) -> Reply {
    match rx {
        Some(r) => crate::acp::wait(r.await),
        None => std::future::pending().await,
    }
}

async fn sleep_opt(t: Option<Instant>) {
    match t {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

// The drain macro's idle reset is overwritten right after at some call sites.
#[allow(unused_assignments)]
pub(crate) async fn supervise(
    d: Arc<Daemon>,
    s: Start,
    mut child: Child,
    mut ctl: mpsc::UnboundedReceiver<Ctl>,
) {
    let (err_tx, mut err_lines) = mpsc::channel::<String>(64);
    if let Some(err) = child.stderr.take() {
        tokio::spawn(read_lines(err, err_tx));
    } else {
        drop(err_tx);
    }
    let (peer, mut incoming) = match (child.stdin.take(), child.stdout.take()) {
        (Some(i), Some(o)) => Peer::start(i, o),
        _ => {
            terminate(&mut child, true);
            let _ = child.wait().await;
            return end(&d, &s, None, ExitReason::Crashed, None);
        }
    };

    let idle = (s.idle_secs > 0).then(|| Duration::from_secs(s.idle_secs));
    let wall_at = (s.wall_secs > 0).then(|| Instant::now() + Duration::from_secs(s.wall_secs));
    let grace = Duration::from_millis(d.config.stop_grace_ms);
    let mut setup_at = Some(Instant::now() + Duration::from_secs(s.setup_secs));
    let mut idle_at: Option<Instant> = None;
    let mut kill_at: Option<Instant> = None;
    let mut reason: Option<ExitReason> = None;
    let mut paused: Option<String> = None;

    let mut phase = Phase::Init;
    let mut caps = acp::AgentCapabilities::default();
    let mut setup_rx = Some(peer.request(method::INITIALIZE, &harness::initialize_request()));
    let mut prompt_rx: Option<oneshot::Receiver<Reply>> = None;
    let mut queue: VecDeque<Queued> = VecDeque::new();
    // The work item of the turn that is running, if its prompt came with one.
    let mut current: Option<WorkItem> = None;
    // The attached driver's turn that is running, if it is one.
    let mut current_turn: Option<u64> = None;
    let asks = Asks::default();
    let mut cancelling = false;
    let mut lines = Lines::default();
    let mut usage = Usage::default();
    let mut replayed = 0u32;

    macro_rules! stop {
        ($r:expr) => {
            if reason.is_none() {
                reason = Some($r);
                terminate(&mut child, false);
                kill_at = Some(Instant::now() + grace);
                setup_at = None;
            }
        };
    }

    // Handle one message from the harness. Replies come on their own
    // channel, so before acting on a reply, drain what the harness sent
    // before it (updates precede the prompt result; replays precede the
    // session/load result).
    macro_rules! on_incoming {
        ($msg:expr) => {
            match $msg {
                Incoming::Notification { method: m, params } if m == method::SESSION_UPDATE => {
                    if let Some(u) = params.get("update") {
                        crate::attach::record(&d, &s.name, s.session, current_turn, u.clone());
                    }
                    if matches!(phase, Phase::Opening { load: true, .. }) {
                        // History replay from session/load: already in our log.
                        replayed += 1;
                    } else {
                        if let Some(u) = render(
                            &d,
                            &s,
                            &mut lines,
                            params,
                            matches!(phase, Phase::Mode { .. }),
                        ) {
                            usage.context_used = Some(u.used);
                            usage.context_size = Some(u.size);
                            if let Some(c) = u.cost {
                                usage.cost = Some(c.amount);
                                usage.currency = Some(c.currency);
                            }
                        }
                        idle_at = idle.map(|i| Instant::now() + i);
                    }
                }
                Incoming::Notification { method: m, params } if m == method::CANCEL_REQUEST => {
                    if let Some(id) = params.get("requestId") {
                        asks.withdraw(&d, id);
                    }
                }
                Incoming::Notification { method: m, .. } => {
                    log::debug!("agent {}: ignoring {m}", s.name)
                }
                Incoming::Request {
                    id,
                    method: m,
                    params,
                } if m == method::REQUEST_PERMISSION => {
                    lines.flush(&d, &s);
                    permission(&d, &s, &peer, &asks, id, params, current.as_ref());
                }
                Incoming::Request {
                    id,
                    method: m,
                    params,
                } if m == method::ELICITATION_CREATE => {
                    lines.flush(&d, &s);
                    elicitation(&d, &s, &peer, &asks, id, params, current.as_ref());
                }
                Incoming::Request { id, method: m, .. } => {
                    // No fs or terminal capabilities were offered.
                    peer.respond_error(id, -32601, &format!("method not found: {m}"));
                }
                Incoming::Noise(line) => {
                    session_log(&d, &s.name, Some(s.session), OutputStream::Stdout, &line);
                }
            }
        };
    }
    macro_rules! drain {
        () => {
            while let Ok(m) = incoming.try_recv() {
                on_incoming!(m);
            }
        };
    }

    let status = loop {
        // Idle counts only while set up, with no turn running and nothing queued.
        let idle_deadline = match phase {
            Phase::Ready { .. } if prompt_rx.is_none() && queue.is_empty() => idle_at,
            _ => None,
        };
        tokio::select! {
            st = child.wait() => break st,
            Some(line) = err_lines.recv() => {
                session_log(&d, &s.name, Some(s.session), OutputStream::Stderr, &line);
            }
            Some(msg) = incoming.recv() => on_incoming!(msg),
            r = opt_reply(&mut setup_rx) => {
                setup_rx = None;
                drain!();
                match setup_step(&d, &s, &peer, &mut phase, &mut caps, r, &mut replayed) {
                    Ok(Some(rx)) => setup_rx = Some(rx),
                    Ok(None) => {
                        setup_at = None;
                        idle_at = idle.map(|i| Instant::now() + i);
                        if let Phase::Ready { sid } = &phase {
                            prompt_rx = next_prompt(&d, &s, &peer, sid, &mut queue, &mut current, &mut current_turn);
                        }
                        publish(&d, &s, prompt_rx.is_some(), queue.len(), &usage);
                    }
                    Err(Fail::Paused(msg)) => {
                        paused = Some(msg.clone());
                        session_log(&d, &s.name, Some(s.session), OutputStream::Daemon, &format!("-- paused: {msg}"));
                        stop!(ExitReason::Paused);
                    }
                    Err(Fail::Error(msg)) => {
                        session_log(&d, &s.name, Some(s.session), OutputStream::Daemon, &format!("-- harness error: {msg}"));
                        log::warn!("agent {}: {msg}", s.name);
                        stop!(ExitReason::Crashed);
                    }
                }
            }
            r = opt_reply(&mut prompt_rx) => {
                prompt_rx = None;
                drain!();
                lines.flush(&d, &s);
                let stop_reason = match r {
                    Ok(v) => match crate::acp::decode::<acp::PromptResponse>(method::SESSION_PROMPT, v) {
                        Ok(p) => word(&p.stop_reason),
                        Err(e) => { log::warn!("agent {}: {e}", s.name); "error".into() }
                    },
                    Err(e) => {
                        session_log(&d, &s.name, Some(s.session), OutputStream::Daemon, &format!("-- turn failed: {e}"));
                        "error".into()
                    }
                };
                // A plan rejected with changes: the revision goes on in the
                // same turn, so the room or editor that asked gets its result
                // and its decisions.
                let revision = asks.lock().revision.take();
                let cancelled = std::mem::take(&mut cancelling);
                if let Some(text) = revision
                    && !cancelled
                    && stop_reason != "error"
                    && reason.is_none()
                    && let Phase::Ready { sid } = &phase
                {
                    let log = |l: &str| session_log(&d, &s.name, Some(s.session), OutputStream::Daemon, l);
                    log(crate::ask::REVISING);
                    log(&format!("> {text}"));
                    // Only the owner can ask for changes.
                    crate::transcript::prompt(&d, &s.name, s.session, &text, Origin::Owner, None);
                    crate::attach::record_prompt(&d, &s.name, s.session, None, &[], &text);
                    let req = acp::PromptRequest::new(sid.clone(), vec![acp::ContentBlock::Text(acp::TextContent::new(text))]);
                    prompt_rx = Some(peer.request(method::SESSION_PROMPT, &req));
                    continue;
                }
                usage.turns += 1;
                session_log(&d, &s.name, Some(s.session), OutputStream::Daemon, &format!("-- turn ended: {stop_reason}"));
                d.emit(Event::SessionTurnEnded {
                    name: s.name.clone(),
                    session: s.session,
                    stop_reason,
                    usage: Some(usage.clone()),
                    item: current.take().map(|w| w.id),
                    turn: current_turn.take(),
                });
                idle_at = idle.map(|i| Instant::now() + i);
                if reason.is_none() && let Phase::Ready { sid } = &phase {
                    prompt_rx = next_prompt(&d, &s, &peer, sid, &mut queue, &mut current, &mut current_turn);
                }
                publish(&d, &s, prompt_rx.is_some(), queue.len(), &usage);
            }
            Some(c) = ctl.recv() => match c {
                c @ (Ctl::Prompt(_) | Ctl::Turn { .. }) => {
                    let q = match c {
                        Ctl::Turn { turn, text, blocks } => Queued { p: Prompt::local(text), blocks, turn: Some(turn) },
                        Ctl::Prompt(p) => Queued { p, blocks: Vec::new(), turn: None },
                        _ => unreachable!(),
                    };
                    let from = match (&q.p.item, q.p.origin) {
                        (Some(w), _) => format!(" [{}]", w.requested_by.as_deref().unwrap_or(&w.id)),
                        (None, Some(o)) if o != Origin::Owner => format!(" [{o}]"),
                        _ => String::new(),
                    };
                    session_log(&d, &s.name, Some(s.session), OutputStream::Daemon, &format!(">{from} {}", q.p.text));
                    crate::transcript::prompt(
                        &d,
                        &s.name,
                        s.session,
                        &q.p.text,
                        q.p.origin.unwrap_or_default(),
                        q.p.item.as_ref().and_then(|w| w.requested_by.clone()),
                    );
                    queue.push_back(q);
                    if prompt_rx.is_none() && reason.is_none() && let Phase::Ready { sid } = &phase {
                        prompt_rx = next_prompt(&d, &s, &peer, sid, &mut queue, &mut current, &mut current_turn);
                    }
                    publish(&d, &s, prompt_rx.is_some(), queue.len(), &usage);
                }
                Ctl::Cancel => {
                    if prompt_rx.is_some() && let Phase::Ready { sid } = &phase {
                        session_log(&d, &s.name, Some(s.session), OutputStream::Daemon, "-- cancelling the turn");
                        cancelling = true;
                        peer.notify(method::SESSION_CANCEL, &acp::CancelNotification::new(sid.clone()));
                        decisions::cancel_session(&d, &s.name, s.session, "cancel");
                    }
                }
                Ctl::Stop(r) => stop!(r),
            },
            _ = sleep_opt(setup_at) => {
                session_log(&d, &s.name, Some(s.session), OutputStream::Daemon, "-- harness error: no ACP answer in time");
                stop!(ExitReason::Crashed);
            }
            _ = sleep_opt(idle_deadline), if reason.is_none() => stop!(ExitReason::IdleTimeout),
            _ = sleep_opt(wall_at), if reason.is_none() => stop!(ExitReason::WallTime),
            _ = sleep_opt(kill_at) => {
                terminate(&mut child, true);
                kill_at = None;
            }
        }
    };
    lines.flush(&d, &s);
    asks.lock().ended = true;
    decisions::cancel_session(&d, &s.name, s.session, "session-ended");
    // Output still in the pipe.
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        while let Some(line) = err_lines.recv().await {
            session_log(&d, &s.name, Some(s.session), OutputStream::Stderr, &line);
        }
    })
    .await;
    if !queue.is_empty() {
        session_log(
            &d,
            &s.name,
            Some(s.session),
            OutputStream::Daemon,
            &format!("-- {} queued prompts dropped", queue.len()),
        );
    }
    let (code, signal) = match &status {
        Ok(st) => (st.code(), exit_signal(st)),
        Err(_) => (None, None),
    };
    let reason = reason.unwrap_or(if code == Some(0) {
        ExitReason::Exited
    } else {
        ExitReason::Crashed
    });
    end(&d, &s, Some((code, signal)), reason, paused);
}

fn end(
    d: &Arc<Daemon>,
    s: &Start,
    status: Option<(Option<i32>, Option<i32>)>,
    reason: ExitReason,
    paused: Option<String>,
) {
    let (code, signal) = status.unwrap_or((None, None));
    if let Some(before) = &s.git_before
        && let Some(w) = crate::gitguard::check_end(&s.workdir, before)
    {
        log::warn!("agent {}: {w}", s.name);
        agents::session_log(d, &s.name, Some(s.session), OutputStream::Daemon, &w);
    }
    agents::finish(
        d,
        &s.name,
        ExitInfo {
            session: s.session,
            reason,
            code,
            signal,
            at: now_unix(),
        },
        paused,
    );
}

enum Fail {
    Paused(String),
    Error(String),
}

/// Advance setup on each reply. Ok(Some) is the next request; Ok(None) means ready.
fn setup_step(
    d: &Arc<Daemon>,
    s: &Start,
    peer: &Peer,
    phase: &mut Phase,
    caps: &mut acp::AgentCapabilities,
    r: Reply,
    replayed: &mut u32,
) -> Result<Option<oneshot::Receiver<Reply>>, Fail> {
    let log = |m: &str| {
        session_log(
            d,
            &s.name,
            Some(s.session),
            OutputStream::Daemon,
            &format!("-- {m}"),
        )
    };
    match std::mem::replace(phase, Phase::Init) {
        Phase::Init => {
            let v = r.map_err(|e| Fail::Error(format!("initialize: {e}")))?;
            let init: acp::InitializeResponse = crate::acp::decode(method::INITIALIZE, v)
                .map_err(|e| Fail::Error(e.to_string()))?;
            if init.protocol_version != ProtocolVersion::V1 {
                return Err(Fail::Paused(format!(
                    "{} speaks ACP protocol {}, this daemon speaks 1",
                    s.harness,
                    init.protocol_version.as_u16()
                )));
            }
            let version = init
                .agent_info
                .as_ref()
                .map(|i| format!("{} {}", i.name, i.version));
            if let Some(info) = &init.agent_info
                && let Some(msg) =
                    harness::drift_message(&s.harness, s.supported.as_deref(), &info.version)
            {
                return Err(Fail::Paused(msg));
            }
            *caps = init.agent_capabilities;
            let hc = harness::capabilities(caps);
            agents::with_session(d, &s.name, s.session, |si| {
                si.harness_version = version.clone();
                si.capabilities = Some(hc.clone());
            });
            log(&format!(
                "harness {}",
                version.as_deref().unwrap_or("(no agentInfo)")
            ));
            Ok(Some(open(s, peer, phase, caps, s.resume.clone())))
        }
        Phase::Opening { resuming, load } => match (r, resuming) {
            (Ok(v), Some(sid)) => {
                if load {
                    let _ = crate::acp::decode::<acp::LoadSessionResponse>(
                        method::SESSION_LOAD,
                        v.clone(),
                    );
                    log(&format!(
                        "resumed harness session {sid} (session/load, {replayed} updates replayed)"
                    ));
                } else {
                    log(&format!("resumed harness session {sid} (session/resume)"));
                }
                Ok(set_mode(d, s, peer, phase, sid, true, &v))
            }
            (Err(e), Some(sid)) => {
                log(&format!(
                    "cannot resume harness session {sid} ({e}); starting a new one"
                ));
                Ok(Some(open(s, peer, phase, caps, None)))
            }
            (Ok(v), None) => {
                let resp: acp::NewSessionResponse =
                    crate::acp::decode(method::SESSION_NEW, v.clone())
                        .map_err(|e| Fail::Error(e.to_string()))?;
                let sid = resp.session_id.0.to_string();
                log(&format!("harness session {sid}"));
                Ok(set_mode(d, s, peer, phase, sid, false, &v))
            }
            (Err(e), None) => Err(Fail::Error(format!("session/new: {e}"))),
        },
        Phase::Mode { sid, resumed, mode } => match r {
            Ok(_) => {
                log(&format!(
                    "permission mode {mode} (permissions {})",
                    s.permissions
                ));
                agents::with_session(d, &s.name, s.session, |si| si.mode = Some(mode.clone()));
                ready(d, s, phase, sid, resumed);
                Ok(None)
            }
            // Fail closed: running in whatever mode the harness picked
            // could skip the decisions the spec asks for.
            Err(e) => Err(Fail::Error(format!(
                "cannot set permission mode {mode} for permissions {}: {e}",
                s.permissions
            ))),
        },
        Phase::Ready { .. } => unreachable!("setup reply after ready"),
    }
}

/// Ask to resume `sid` (resume preferred, then load), or start a new session.
fn open(
    s: &Start,
    peer: &Peer,
    phase: &mut Phase,
    caps: &acp::AgentCapabilities,
    sid: Option<String>,
) -> oneshot::Receiver<Reply> {
    let mcp: Vec<acp::McpServer> = s
        .mcp
        .iter()
        .filter_map(|m| m.server(caps.mcp_capabilities.http))
        .collect();
    match sid {
        Some(sid) if caps.session_capabilities.resume.is_some() => {
            *phase = Phase::Opening {
                resuming: Some(sid.clone()),
                load: false,
            };
            peer.request(
                method::SESSION_RESUME,
                &acp::ResumeSessionRequest::new(sid, s.workdir.clone()).mcp_servers(mcp),
            )
        }
        Some(sid) if caps.load_session => {
            *phase = Phase::Opening {
                resuming: Some(sid.clone()),
                load: true,
            };
            peer.request(
                method::SESSION_LOAD,
                &acp::LoadSessionRequest::new(sid, s.workdir.clone()).mcp_servers(mcp),
            )
        }
        _ => {
            *phase = Phase::Opening {
                resuming: None,
                load: false,
            };
            peer.request(
                method::SESSION_NEW,
                &acp::NewSessionRequest::new(s.workdir.clone()).mcp_servers(mcp),
            )
        }
    }
}

/// Set the permission mode for the spec's `permissions`, if the harness
/// offers modes and is not in it already. Some(rx) while the request runs;
/// None when the session is ready.
fn set_mode(
    d: &Arc<Daemon>,
    s: &Start,
    peer: &Peer,
    phase: &mut Phase,
    sid: String,
    resumed: bool,
    result: &Value,
) -> Option<oneshot::Receiver<Reply>> {
    let log = |m: &str| {
        session_log(
            d,
            &s.name,
            Some(s.session),
            OutputStream::Daemon,
            &format!("-- {m}"),
        )
    };
    let Some(offer) = modes::offered(result) else {
        log(&format!(
            "{} offers no permission modes; it decides what to ask (permissions {})",
            s.harness, s.permissions
        ));
        ready(d, s, phase, sid, resumed);
        return None;
    };
    let current = offer.current().to_string();
    let Some(want) = modes::pick(&s.harness, &offer, s.permissions) else {
        log(&format!(
            "{} offers none of the modes for permissions {} ({}); staying in {current}",
            s.harness,
            s.permissions,
            modes::candidates(&s.harness, s.permissions).join(", ")
        ));
        agents::with_session(d, &s.name, s.session, |si| si.mode = Some(current.clone()));
        ready(d, s, phase, sid, resumed);
        return None;
    };
    if want == current {
        log(&format!(
            "permission mode {want} (permissions {})",
            s.permissions
        ));
        agents::with_session(d, &s.name, s.session, |si| si.mode = Some(want.clone()));
        ready(d, s, phase, sid, resumed);
        return None;
    }
    let rx = match &offer {
        Offer::Config { id, .. } => peer.request(
            method::SESSION_SET_CONFIG_OPTION,
            &acp::SetSessionConfigOptionRequest::new(sid.clone(), id.clone(), want.as_str()),
        ),
        Offer::Modes { .. } => peer.request(
            method::SESSION_SET_MODE,
            &acp::SetSessionModeRequest::new(sid.clone(), want.clone()),
        ),
    };
    *phase = Phase::Mode {
        sid,
        resumed,
        mode: want,
    };
    Some(rx)
}

fn ready(d: &Arc<Daemon>, s: &Start, phase: &mut Phase, sid: String, resumed: bool) {
    agents::set_harness_session(d, &s.name, s.session, &sid, resumed);
    *phase = Phase::Ready { sid };
}

fn next_prompt(
    d: &Daemon,
    s: &Start,
    peer: &Peer,
    sid: &str,
    queue: &mut VecDeque<Queued>,
    current: &mut Option<WorkItem>,
    current_turn: &mut Option<u64>,
) -> Option<oneshot::Receiver<Reply>> {
    let q = queue.pop_front()?;
    *current = q.p.item;
    *current_turn = q.turn;
    crate::attach::record_prompt(d, &s.name, s.session, q.turn, &q.blocks, &q.p.text);
    let blocks = if q.blocks.is_empty() {
        None
    } else {
        serde_json::from_value::<Vec<acp::ContentBlock>>(Value::Array(q.blocks)).ok()
    };
    let blocks =
        blocks.unwrap_or_else(|| vec![acp::ContentBlock::Text(acp::TextContent::new(q.p.text))]);
    let req = acp::PromptRequest::new(sid.to_string(), blocks);
    Some(peer.request(method::SESSION_PROMPT, &req))
}

fn publish(d: &Arc<Daemon>, s: &Start, busy: bool, queued: usize, usage: &Usage) {
    agents::with_session(d, &s.name, s.session, |si| {
        si.busy = busy;
        si.queued_prompts = queued as u32;
        si.usage = Some(usage.clone());
    });
}

pub(crate) fn word<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".into())
}

/// Record a mode the harness reports. Logged when it changes, except while
/// the daemon is setting it (the set's answer is logged instead).
fn mode_changed(d: &Daemon, s: &Start, lines: &mut Lines, mode: String, quiet: bool) {
    if agents::get_session_mode(d, &s.name, s.session).as_deref() == Some(mode.as_str()) {
        return;
    }
    if !quiet {
        lines.flush(d, s);
        session_log(
            d,
            &s.name,
            Some(s.session),
            OutputStream::Daemon,
            &format!("-- permission mode now {mode}"),
        );
    }
    agents::with_session(d, &s.name, s.session, |si| si.mode = Some(mode));
}

/// Log one `session/update`. Returns a usage update if it was one.
/// `setting_mode`: a mode change is in flight.
fn render(
    d: &Daemon,
    s: &Start,
    lines: &mut Lines,
    params: Value,
    setting_mode: bool,
) -> Option<acp::UsageUpdate> {
    let n: acp::SessionNotification = match serde_json::from_value(params.clone()) {
        Ok(n) => n,
        Err(_) => {
            // A newer update kind than this schema knows.
            let kind = params
                .pointer("/update/sessionUpdate")
                .and_then(Value::as_str)
                .unwrap_or("?");
            log::debug!("agent {}: unknown session update {kind}", s.name);
            return None;
        }
    };
    let text = |c: &acp::ContentBlock| match c {
        acp::ContentBlock::Text(t) => t.text.clone(),
        acp::ContentBlock::Image(_) => "[image]".into(),
        acp::ContentBlock::Audio(_) => "[audio]".into(),
        acp::ContentBlock::ResourceLink(r) => format!("[{}]", r.uri),
        _ => "[resource]".into(),
    };
    let log_line =
        |stream: OutputStream, line: &str| session_log(d, &s.name, Some(s.session), stream, line);
    match n.update {
        acp::SessionUpdate::AgentMessageChunk(c) => {
            lines.push(d, s, OutputStream::Agent, &text(&c.content))
        }
        acp::SessionUpdate::AgentThoughtChunk(c) => {
            lines.push(d, s, OutputStream::Thought, &text(&c.content))
        }
        acp::SessionUpdate::UserMessageChunk(_) => {}
        acp::SessionUpdate::ToolCall(t) => {
            lines.flush(d, s);
            crate::transcript::tool(
                d,
                &s.name,
                s.session,
                t.tool_call_id.0.to_string(),
                Some(t.title.clone()),
                Some(word(&t.kind)),
                Some(word(&t.status)),
            );
            log_line(
                OutputStream::Tool,
                &format!("{} [{}] {}", t.title, word(&t.kind), word(&t.status)),
            );
        }
        acp::SessionUpdate::ToolCallUpdate(u) => {
            if u.fields.status.is_some() || u.fields.title.is_some() {
                lines.flush(d, s);
                crate::transcript::tool(
                    d,
                    &s.name,
                    s.session,
                    u.tool_call_id.0.to_string(),
                    u.fields.title.clone(),
                    u.fields.kind.as_ref().map(word),
                    u.fields.status.as_ref().map(word),
                );
                let title = u
                    .fields
                    .title
                    .clone()
                    .unwrap_or_else(|| u.tool_call_id.0.to_string());
                let status = u.fields.status.as_ref().map(word).unwrap_or_default();
                log_line(OutputStream::Tool, format!("{title} {status}").trim_end());
            }
        }
        acp::SessionUpdate::Plan(p) => {
            lines.flush(d, s);
            for e in p.entries {
                let mark = match word(&e.status).as_str() {
                    "completed" => "[x]",
                    "in_progress" => "[~]",
                    _ => "[ ]",
                };
                log_line(OutputStream::Plan, &format!("{mark} {}", e.content));
            }
        }
        acp::SessionUpdate::UsageUpdate(u) => {
            lines.flush(d, s);
            let cost = u
                .cost
                .as_ref()
                .map(|c| format!(", cost {:.4} {}", c.amount, c.currency))
                .unwrap_or_default();
            log_line(
                OutputStream::Usage,
                &format!("context {}/{}{cost}", u.used, u.size),
            );
            return Some(u);
        }
        acp::SessionUpdate::CurrentModeUpdate(m) => {
            mode_changed(d, s, lines, m.current_mode_id.0.to_string(), setting_mode)
        }
        acp::SessionUpdate::ConfigOptionUpdate(u) => {
            if let Some(o) = modes::mode_option(&u.config_options) {
                mode_changed(d, s, lines, o.current().to_string(), setting_mode);
            }
        }
        other => log::debug!("agent {}: session update {:?}", s.name, word(&other)),
    }
    None
}

/// Questions and plans of one session, shared with the tasks waiting on them.
#[derive(Clone, Default)]
struct Asks(Arc<Mutex<AsksInner>>);

#[derive(Default)]
struct AsksInner {
    /// Harness request id -> the decision it waits on (empty between two
    /// questions of a form). A withdrawn request is not in it.
    open: HashMap<String, String>,
    /// The prompt that revises a plan once the harness ends this one.
    revision: Option<String>,
    ended: bool,
}

impl Asks {
    fn lock(&self) -> MutexGuard<'_, AsksInner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn open(&self, id: &Value) {
        self.lock().open.insert(id.to_string(), String::new());
    }

    /// Queue a decision for harness request `id`. None: the session ended
    /// or the harness withdrew the request.
    fn ask(
        &self,
        d: &Arc<Daemon>,
        id: &Value,
        decision: Decision,
        deny: Option<String>,
        policy: &DecisionPolicy,
    ) -> Option<oneshot::Receiver<DecisionAnswer>> {
        // Under the lock, so a session ending now cancels it too.
        let mut g = self.lock();
        if g.ended || !g.open.contains_key(&id.to_string()) {
            return None;
        }
        let (dec, rx) = decisions::ask(d, decision, deny, policy);
        g.open.insert(id.to_string(), dec);
        Some(rx)
    }

    fn withdraw(&self, d: &Arc<Daemon>, id: &Value) {
        let dec = self.lock().open.remove(&id.to_string());
        if let Some(dec) = dec {
            decisions::withdraw(d, &dec);
        }
    }

    fn close(&self, id: &Value) {
        self.lock().open.remove(&id.to_string());
    }
}

/// Turn an ACP permission request into a decision; answer when it settles.
fn permission(
    d: &Arc<Daemon>,
    s: &Start,
    peer: &Arc<Peer>,
    asks: &Asks,
    id: Value,
    params: Value,
    item: Option<&WorkItem>,
) {
    let req: acp::RequestPermissionRequest = match serde_json::from_value(params) {
        Ok(r) => r,
        Err(e) => {
            peer.respond_error(id, -32602, &format!("bad params: {e}"));
            return;
        }
    };
    if let Some(plan) = crate::ask::plan_of(&req) {
        return plan_decision(d, s, peer, asks, id, (req, plan), item);
    }
    let kind_of = |o: &acp::PermissionOption| word(&o.kind);
    let deny = ["reject_once", "reject_always"].iter().find_map(|k| {
        req.options
            .iter()
            .find(|o| kind_of(o) == *k)
            .map(|o| o.option_id.0.to_string())
    });
    let title = req
        .tool_call
        .fields
        .title
        .clone()
        .unwrap_or_else(|| "a tool call".into());
    let detail = req.tool_call.fields.raw_input.as_ref().map(|v| {
        match v.get("command").and_then(Value::as_str) {
            Some(c) => c.to_string(),
            None => v.to_string(),
        }
    });
    let decision = Decision {
        id: String::new(),
        agent: s.name.clone(),
        session: Some(s.session),
        kind: DecisionKind::Permission,
        prompt: format!("Allow {title}?"),
        options: req
            .options
            .iter()
            .map(|o| DecisionOption {
                id: o.option_id.0.to_string(),
                label: o.name.clone(),
                description: Some(kind_of(o)),
            })
            .collect(),
        recommended: None,
        allow_text: false,
        context: DecisionContext {
            room: item.and_then(|w| w.room.clone()),
            requested_by: item.and_then(|w| w.requested_by.clone()),
            detail,
            extra: json!({
                "item": item.map(|w| w.id.clone()),
                "harness": s.harness,
                "tool_call_id": req.tool_call.tool_call_id.0.to_string(),
                "tool_kind": req.tool_call.fields.kind.as_ref().map(word),
                // For attached clients, which show the request as the harness sent it.
                "acp_tool_call": serde_json::to_value(&req.tool_call).unwrap_or_default(),
            }),
        },
        asked_at: 0,
        deadline: None,
    };
    let (_, rx) = decisions::ask(d, decision, deny, &s.decisions);
    let peer = peer.clone();
    tokio::spawn(async move {
        let outcome = match rx.await.ok().and_then(|a| a.option) {
            Some(opt) => {
                acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(opt))
            }
            None => acp::RequestPermissionOutcome::Cancelled,
        };
        let resp = acp::RequestPermissionResponse::new(outcome);
        peer.respond(id, serde_json::to_value(resp).unwrap_or_default());
    });
}

fn context_of(item: Option<&WorkItem>, detail: Option<String>, extra: Value) -> DecisionContext {
    DecisionContext {
        room: item.and_then(|w| w.room.clone()),
        requested_by: item.and_then(|w| w.requested_by.clone()),
        detail,
        extra,
    }
}

/// A plan the harness proposes: a plan decision; the answer picks the
/// harness option, and changes go to the session as its next prompt.
fn plan_decision(
    d: &Arc<Daemon>,
    s: &Start,
    peer: &Arc<Peer>,
    asks: &Asks,
    id: Value,
    (req, plan): (acp::RequestPermissionRequest, String),
    item: Option<&WorkItem>,
) {
    let (yes, no) = crate::ask::plan_answers(&req, s.permissions);
    let decision = Decision {
        id: String::new(),
        agent: s.name.clone(),
        session: Some(s.session),
        kind: DecisionKind::Plan,
        prompt: "Approve this plan?".into(),
        options: crate::ask::plan_options(),
        recommended: None,
        allow_text: true,
        context: context_of(
            item,
            Some(plan),
            json!({
                "item": item.map(|w| w.id.clone()),
                "harness": s.harness,
                "tool_call_id": req.tool_call.tool_call_id.0.to_string(),
                "harness_options": {"yes": yes, "no": no},
                "acp_tool_call": serde_json::to_value(&req.tool_call).unwrap_or_default(),
            }),
        ),
        asked_at: 0,
        deadline: None,
    };
    asks.open(&id);
    let Some(rx) = asks.ask(
        d,
        &id,
        decision,
        Some(cortadis_daemon_protocol::decision::plan::NO.into()),
        &s.decisions,
    ) else {
        return;
    };
    let (peer, asks) = (peer.clone(), asks.clone());
    tokio::spawn(async move {
        let verdict = rx.await.ok().and_then(|a| crate::ask::plan_verdict(&a));
        let (outcome, changes) = match verdict {
            Some(Ok(())) => (Some(yes), None),
            Some(Err(changes)) => (Some(no), changes),
            None => (None, None),
        };
        let outcome = match outcome {
            Some(opt) if !opt.is_empty() => {
                acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(opt))
            }
            _ => acp::RequestPermissionOutcome::Cancelled,
        };
        asks.close(&id);
        if let Some(text) = changes {
            // The harness stops planning on a reject. Set before it hears
            // so, for the supervisor to send when the prompt returns.
            asks.lock().revision = Some(format!("Revise the plan: {text}"));
        }
        let resp = acp::RequestPermissionResponse::new(outcome);
        peer.respond(id, serde_json::to_value(resp).unwrap_or_default());
    });
}

/// A harness question (form elicitation): one decision per question, in
/// order; the form is answered once all are, or cancelled.
fn elicitation(
    d: &Arc<Daemon>,
    s: &Start,
    peer: &Arc<Peer>,
    asks: &Asks,
    id: Value,
    params: Value,
    item: Option<&WorkItem>,
) {
    let mode = params.get("mode").and_then(Value::as_str).unwrap_or("");
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let questions = match params.get("requestedSchema") {
        Some(schema) if mode == "form" => crate::ask::questions(&message, schema),
        _ => Vec::new(),
    };
    if questions.is_empty() {
        // URL mode (never advertised) or a form with nothing to ask.
        session_log(
            d,
            &s.name,
            Some(s.session),
            OutputStream::Daemon,
            &format!("-- declined a {mode} elicitation with nothing to ask: {message}"),
        );
        peer.respond(id, json!({"action": "decline"}));
        return;
    }
    let tool_call_id = params
        .get("toolCallId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let total = questions.len();
    let (d, peer, asks, policy) = (d.clone(), peer.clone(), asks.clone(), s.decisions.clone());
    let base = Decision {
        id: String::new(),
        agent: s.name.clone(),
        session: Some(s.session),
        kind: DecisionKind::Question,
        prompt: String::new(),
        options: Vec::new(),
        recommended: None,
        allow_text: false,
        context: context_of(
            item,
            None,
            json!({
                "item": item.map(|w| w.id.clone()),
                "harness": s.harness,
                "tool_call_id": tool_call_id,
            }),
        ),
        asked_at: 0,
        deadline: None,
    };
    asks.open(&id);
    tokio::spawn(async move {
        let mut content = serde_json::Map::new();
        for (i, q) in questions.iter().enumerate() {
            let mut dec = base.clone();
            dec.prompt = q.prompt.clone();
            dec.options = q.options();
            dec.recommended = q.recommended_id();
            dec.allow_text = q.allow_text();
            dec.context.detail =
                (message.trim() != q.prompt && !message.trim().is_empty()).then(|| message.clone());
            if total > 1 {
                dec.context.extra["question"] = json!({"index": i + 1, "of": total});
            }
            let answered = match asks.ask(&d, &id, dec, None, &policy) {
                Some(rx) => rx.await.is_ok_and(|a| q.fill(&a, &mut content)),
                None => false,
            };
            if !answered {
                asks.close(&id);
                peer.respond(id, json!({"action": "cancel"}));
                return;
            }
        }
        asks.close(&id);
        peer.respond(id, json!({"action": "accept", "content": content}));
    });
}

async fn read_lines<R: AsyncRead + Unpin>(r: R, tx: mpsc::Sender<String>) {
    let mut lines = BufReader::new(r).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if tx.send(line).await.is_err() {
            break;
        }
    }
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
pub fn terminate(child: &mut Child, force: bool) {
    if let Some(pid) = child.id() {
        let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
        // SAFETY: kill(2) on the group we created for this child.
        unsafe { libc::kill(-(pid as i32), sig) };
    }
}

#[cfg(not(unix))]
pub fn terminate(child: &mut Child, _force: bool) {
    let _ = child.start_kill();
}
