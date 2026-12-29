//! Attached sessions (#8): the driver lock per agent and a bounded replay
//! buffer of each agent's recent ACP updates, for `agent.attach`.
//!
//! The session supervisor calls [`record`] for every `session/update` the
//! harness sends (and for the prompt that starts each turn); it goes into
//! the agent's ring and out as an `AcpUpdate` event. Nothing here runs on
//! its own: no timers, no tasks.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

use cortadis_daemon_protocol::attach::{Attachment, Role};
use cortadis_daemon_protocol::events::Event;
use cortadis_daemon_protocol::rpc::{RpcError, codes};
use serde_json::{Value, json};

use crate::agents::now_unix;
use crate::daemon::Daemon;

/// Replay kept per agent, in bytes of JSON.
const RING_BYTES: usize = 256 * 1024;

#[derive(Default)]
pub struct Attach {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    drivers: HashMap<String, Attachment>,
    rings: HashMap<String, Ring>,
    /// The harness's latest `available_commands_update` per agent, with its
    /// session: state rather than history, so it is kept out of the ring.
    commands: HashMap<String, (u64, Value)>,
}

#[derive(Default)]
struct Ring {
    session: u64,
    items: VecDeque<(Value, usize)>,
    bytes: usize,
}

impl Ring {
    fn push(&mut self, update: Value) {
        // Join streamed text into the previous chunk of the same kind.
        if let (Some(kind), Some(text)) = (chunk_kind(&update), chunk_text(&update))
            && let Some((last, size)) = self.items.back_mut()
            && chunk_kind(last) == Some(kind)
            && let Some(prev) = last.pointer_mut("/content/text")
            && let Some(p) = prev.as_str()
        {
            *prev = Value::String(format!("{p}{text}"));
            *size += text.len();
            self.bytes += text.len();
        } else {
            let size = update.to_string().len();
            self.items.push_back((update, size));
            self.bytes += size;
        }
        while self.bytes > RING_BYTES && self.items.len() > 1 {
            if let Some((_, n)) = self.items.pop_front() {
                self.bytes -= n;
            }
        }
    }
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

impl Attach {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn driver(&self, name: &str) -> Option<Attachment> {
        self.lock().drivers.get(name).cloned()
    }

    /// The replay, then the harness's current commands (if any).
    fn history(&self, name: &str) -> Vec<Value> {
        let g = self.lock();
        let mut out: Vec<Value> = g
            .rings
            .get(name)
            .map(|r| r.items.iter().map(|(v, _)| v.clone()).collect())
            .unwrap_or_default();
        if let Some((session, cmds)) = g.commands.get(name)
            && g.rings.get(name).is_none_or(|r| r.session == *session)
        {
            out.push(cmds.clone());
        }
        out
    }

    /// Forget an agent that was removed.
    pub fn forget(&self, name: &str) {
        let mut g = self.lock();
        g.rings.remove(name);
        g.drivers.remove(name);
        g.commands.remove(name);
    }
}

/// Updates the proxy never forwards: the harness's own modes and config
/// options belong to the daemon, not to the client. Its slash commands do
/// go through (the proxy adds its own next to them).
fn private_update(update: &Value) -> bool {
    matches!(
        update.get("sessionUpdate").and_then(Value::as_str),
        Some("current_mode_update" | "config_option_update" | "session_info_update")
    )
}

fn commands_update(update: &Value) -> bool {
    update.get("sessionUpdate").and_then(Value::as_str) == Some("available_commands_update")
}

/// One ACP `SessionUpdate` of `name`'s session `session`: into the ring and
/// out as an `AcpUpdate` event. Redacted like the session log.
pub fn record(d: &Daemon, name: &str, session: u64, turn: Option<u64>, update: Value) {
    if private_update(&update) {
        return;
    }
    let text = update.to_string();
    let update = match d.redact.apply(&text) {
        std::borrow::Cow::Borrowed(_) => update,
        std::borrow::Cow::Owned(s) => serde_json::from_str(&s).unwrap_or(Value::Null),
    };
    {
        let mut guard = d.attach.lock();
        let g = &mut *guard;
        let ring = g.rings.entry(name.to_string()).or_default();
        if ring.session != session {
            *ring = Ring {
                session,
                ..Default::default()
            };
        }
        if commands_update(&update) {
            g.commands
                .insert(name.to_string(), (session, update.clone()));
        } else {
            ring.push(update.clone());
            if g.commands.get(name).is_some_and(|(s, _)| *s != session) {
                g.commands.remove(name);
            }
        }
    }
    d.emit(Event::AcpUpdate {
        name: name.to_string(),
        session,
        turn,
        update,
    });
}

/// The prompt that starts a turn, as `user_message_chunk` updates, so
/// watchers (and replays) see what the agent was asked.
pub fn record_prompt(
    d: &Daemon,
    name: &str,
    session: u64,
    turn: Option<u64>,
    blocks: &[Value],
    text: &str,
) {
    if blocks.is_empty() {
        let update = json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": text}});
        return record(d, name, session, turn, update);
    }
    for b in blocks {
        let update = json!({"sessionUpdate": "user_message_chunk", "content": b});
        record(d, name, session, turn, update);
    }
}

/// Take or watch `name` for the connection `conn`. Returns the role, the
/// driver and the replay.
pub fn attach(
    d: &Daemon,
    name: &str,
    conn: u64,
    client: &str,
    take_over: bool,
    history: bool,
) -> (Role, Option<Attachment>, Vec<Value>) {
    let changed;
    let (role, driver) = {
        let mut g = d.attach.lock();
        let current = g.drivers.get(name);
        let mine = current.is_some_and(|a| a.id == conn);
        if current.is_none() || take_over || mine {
            changed = !mine;
            let a = match current {
                Some(a) if mine => a.clone(),
                _ => Attachment {
                    id: conn,
                    client: client.to_string(),
                    since: now_unix(),
                },
            };
            g.drivers.insert(name.to_string(), a.clone());
            (Role::Driver, Some(a))
        } else {
            changed = false;
            (Role::Watcher, current.cloned())
        }
    };
    if changed {
        log::info!(
            "agent {name}: driven by {client} (attachment {conn}){}",
            if take_over { ", taken over" } else { "" }
        );
        d.emit(Event::DriverChanged {
            name: name.to_string(),
            driver: driver.clone(),
        });
    }
    let replay = if history {
        d.attach.history(name)
    } else {
        Vec::new()
    };
    (role, driver, replay)
}

/// Release the driver lock if `conn` holds it.
pub fn detach(d: &Daemon, name: &str, conn: u64) {
    let released = {
        let mut g = d.attach.lock();
        if g.drivers.get(name).is_some_and(|a| a.id == conn) {
            g.drivers.remove(name);
            true
        } else {
            false
        }
    };
    if released {
        log::info!("agent {name}: driver detached (attachment {conn})");
        d.emit(Event::DriverChanged {
            name: name.to_string(),
            driver: None,
        });
    }
}

/// Refuse an attached watcher. A free lock is claimed when `claim`.
pub fn check_driver(
    d: &Daemon,
    name: &str,
    conn: u64,
    client: &str,
    claim: bool,
) -> Result<(), RpcError> {
    let driver = d.attach.driver(name);
    match driver {
        Some(a) if a.id == conn => Ok(()),
        Some(a) => Err(RpcError::new(
            codes::NOT_DRIVER,
            format!(
                "{name} is driven by {}; this client is watching read only. Take over to drive it.",
                a.client
            ),
        )
        .with_data(serde_json::to_value(&a).unwrap_or_default())),
        None if claim => {
            attach(d, name, conn, client, false, false);
            Ok(())
        }
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_joins_chunks_and_stays_bounded() {
        let mut r = Ring::default();
        let chunk = |t: &str| json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": t}});
        r.push(chunk("ec"));
        r.push(chunk("ho"));
        r.push(json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "x"}));
        r.push(chunk("again"));
        assert_eq!(r.items.len(), 3);
        assert_eq!(r.items[0].0["content"]["text"], "echo");
        let big = "x".repeat(10_000);
        for _ in 0..100 {
            r.push(json!({"sessionUpdate": "tool_call", "title": big}));
        }
        assert!(r.bytes <= RING_BYTES);
        assert!(r.items.len() < 30);
    }

    #[test]
    fn private_updates() {
        assert!(private_update(
            &json!({"sessionUpdate": "current_mode_update"})
        ));
        assert!(!private_update(&json!({"sessionUpdate": "plan"})));
        assert!(!private_update(
            &json!({"sessionUpdate": "available_commands_update"})
        ));
    }
}
