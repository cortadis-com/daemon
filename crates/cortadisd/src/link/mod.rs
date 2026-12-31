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

pub mod account;
mod cards;
mod connection;
mod identity;
mod intake;
mod reply;
mod util;

use std::sync::Arc;
use std::time::Duration;

use cortadis_daemon_protocol::events::{Event, OutputStream};
use rtp::machine::{self as wire};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use crate::daemon::Daemon;

use account::{is_unauthorized, sign_in, sign_out_reason, watch_credentials};
use cards::Cards;
use connection::{NOT_SIGNED_IN, STABLE, Ws, next_ws};
use identity::{Identity, load_state};
use intake::Intake;
use reply::Turns;
use util::{origin_of, sleep_opt, str_of};

pub use connection::{DEFAULT_API, Settings, backoff, is_dev, person_token, socket_for};
pub use identity::{credentials, keychain_entries, token_key};
pub use intake::{DEBOUNCE, MAX_AGENT_STREAK, names_it, names_of, to_the_room};
pub use reply::{PASS, PASS_LINE, cut_reply, is_pass_line, note_pass, reply_text};

struct Link {
    pub(super) d: Arc<Daemon>,
    pub(super) s: Settings,
    pub(super) http: ureq::Agent,
    pub(super) identity: Identity,
    pub(super) intake: Intake,
    pub(super) cards: Cards,
    pub(super) turns: Turns,
    pub(super) machine_name: String,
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
        identity: Identity::new(state),
        intake: Intake::default(),
        cards: Cards::default(),
        turns: Turns::default(),
    };
    log::info!("cortadis link: {} ({})", link.s.api_url, link.s.socket_url);
    Some(tokio::spawn(link.run(events)))
}

impl Link {
    async fn run(mut self, mut events: broadcast::Receiver<Event>) {
        let mut ws: Option<Ws> = None;
        let mut retry_at = Some(Instant::now());
        let mut attempt = 0u32;
        let mut connected_at = Instant::now();
        let mut ping_at: Option<Instant> = None;
        let (creds_tx, mut creds_rx) = tokio::sync::mpsc::unbounded_channel();
        let api = self.s.api_url.clone();
        std::thread::Builder::new()
            .name("cortadis-creds".into())
            .spawn(move || watch_credentials(api, creds_tx))
            .ok();
        if self.d.account.signed_out() {
            retry_at = None;
        }
        loop {
            if self.d.account.signed_out() && ws.is_some() {
                ws = None;
                ping_at = None;
                self.clear_socket_agents();
                retry_at = None;
            }
            tokio::select! {
                ev = events.recv() => match ev {
                    Ok(e) => self.on_event(&mut ws, e).await,
                    Err(broadcast::error::RecvError::Lagged(n)) => log::warn!("cortadis link: missed {n} daemon events"),
                    Err(broadcast::error::RecvError::Closed) => return,
                },
                Some(()) = creds_rx.recv() => {
                    while creds_rx.try_recv().is_ok() {}
                    if self.d.account.credentials_changed(&self.d, &self.s.api_url) {
                        log::info!("cortadis link: credentials changed; reconnecting");
                        ws = None;
                        ping_at = None;
                        self.clear_socket_agents();
                        attempt = 0;
                        retry_at = Some(Instant::now());
                    }
                }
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
                        self.clear_socket_agents();
                        if self.d.account.signed_out() {
                            retry_at = None;
                        } else {
                            self.d.account.set_reconnecting(&self.d, "socket closed");
                            if connected_at.elapsed() >= STABLE { attempt = 0; }
                            let wait = backoff(self.s.backoff_min, self.s.backoff_max, attempt);
                            attempt = attempt.saturating_add(1);
                            log::info!("cortadis link: reconnecting in {} ms", wait.as_millis());
                            retry_at = Some(Instant::now() + wait);
                        }
                    }
                }
                _ = sleep_opt(retry_at) => {
                    retry_at = None;
                    if self.d.account.signed_out() {
                        continue;
                    }
                    match self.connect().await {
                        Ok(w) => {
                            ws = Some(w);
                            connected_at = Instant::now();
                            ping_at = Some(Instant::now() + self.s.heartbeat);
                            self.d.account.set_connected(&self.d, &self.s.api_url);
                            self.attach_all(&mut ws).await;
                            if self.d.account.signed_out() {
                                ws = None;
                                ping_at = None;
                                retry_at = None;
                            }
                        }
                        Err(e) => {
                            if e.starts_with(NOT_SIGNED_IN) {
                                self.d.account.set_signed_out(
                                    &self.d,
                                    None,
                                    e.clone(),
                                    None,
                                );
                                log::info!("cortadis link: {e}");
                                retry_at = None;
                            } else if is_unauthorized(&e) {
                                let token = sign_in(&self.s.api_url).map(|s| s.token);
                                self.d.account.set_signed_out(
                                    &self.d,
                                    Some(sign_out_reason(&e)),
                                    e.clone(),
                                    token,
                                );
                                log::info!("cortadis link: {e}; signed out");
                                retry_at = None;
                            } else {
                                self.d.account.set_reconnecting(&self.d, e.clone());
                                let wait = backoff(self.s.backoff_min, self.s.backoff_max, attempt);
                                attempt = attempt.saturating_add(1);
                                log::info!("cortadis link: {e}; retrying in {} ms", wait.as_millis());
                                retry_at = Some(Instant::now() + wait);
                            }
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
                self.note_attached(agent, local.clone());
                self.subscribe_all(ws, &local).await;
            }
            ("detached", Some(agent)) => {
                let reason = str_of(&frame, "reason").to_string();
                let local = self.take_attached(&agent);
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
                if self.is_attached(&agent) {
                    for id in new {
                        log::info!("cortadis link: {local} joined room {id}");
                        self.mark_backfill(&local, &id);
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
                let Some(rooms) = self.rooms_except(&local, &room) else {
                    return;
                };
                log::info!("cortadis link: {local} left room {room}");
                self.sync_rooms(&local, &rooms);
            }
            ("subscribed", Some(agent)) => {
                if let Some(local) = self.local_of(&agent)
                    && self.linked_id(&local).is_some()
                {
                    let room = str_of(&frame, "room").to_string();
                    let seq = frame.get("seq").and_then(Value::as_i64).unwrap_or(0);
                    self.note_subscribed(&local, room.clone(), seq);
                    self.clear_backfill(local, room);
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

    async fn on_event(&mut self, ws: &mut Option<Ws>, e: Event) {
        match e {
            Event::AgentCreated { agent } | Event::AgentUpdated { agent } => {
                let name = agent.spec.name.clone();
                // Renamed: the link's record follows the Cortadis agent.
                if let Some(c) = &agent.cortadis {
                    let l = self.linked_as(&name, c);
                    if let Some(local) = self.attached_local_mut(&l.id) {
                        *local = name.clone();
                    }
                }
                let linked = self.linked_id(&name);
                let attached = linked.as_ref().is_some_and(|id| self.is_attached(id));
                if agent.machine != self.d.machine {
                    // Moved to another machine: its daemon acts for it now.
                    if let Some(id) = linked.filter(|_| attached) {
                        self.take_attached(&id);
                        self.send(ws, json!({"op": "detach", "agent": id})).await;
                    }
                    return;
                }
                if ws.is_none() {
                    return;
                }
                if !attached {
                    if !self.attach_blocked(&name)
                        && let Err(e) = self.attach(ws, &agent).await
                    {
                        log::warn!("cortadis link: agent {name}: {e}");
                    }
                    return;
                }
                // New rooms: subscribe to them.
                let known = self.room_labels(&name);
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
                self.drop_pending(&name);
                if let Some(l) = self.take_linked(&name) {
                    if self.take_attached(&l.id).is_some() {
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
                OutputStream::Agent => self.push_reply(name, line),
                OutputStream::Tool => {
                    // Text before a tool call is narration; the reply is what follows.
                    self.clear_reply(&name);
                    self.progress(ws, &name, &line).await
                }
                // Exactly the proxy's line: the link's own "-- passed in ..."
                // must not count as a pass for the next turn.
                OutputStream::Daemon if is_pass_line(&line) => {
                    self.note_turn_pass(name);
                }
                // The turn goes on with a revised plan; its reply is the one.
                OutputStream::Daemon if line == crate::ask::REVISING => {
                    self.reset_turn(&name);
                }
                _ => {}
            },
            Event::SessionTurnEnded {
                name,
                stop_reason,
                item,
                ..
            } => {
                let (reply, pass) = self.take_turn(&name);
                match item {
                    Some(i) => match self.take_item(&i) {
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
                self.reset_turn(&name);
            }
            Event::SessionExited { name, .. } => {
                self.reset_turn(&name);
                self.release(&name);
            }
            Event::DecisionRequested { decision } => {
                self.note_trust_ask(&decision);
                self.card(decision).await
            }
            Event::DecisionResolved { id, agent, answer } => {
                self.note_trust_resolved(
                    &id,
                    &agent,
                    answer.option.as_deref() == Some(crate::trust::ALLOW),
                );
                self.settle_card(&id, &answer).await;
            }
            _ => {}
        }
    }
}
