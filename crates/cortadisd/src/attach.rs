//! Attached sessions (#8): the driver lock per agent. Replay for
//! `agent.attach` comes from the transcript store.
//!
//! The session supervisor calls [`record`] for every `session/update` the
//! harness sends (and for the prompt that starts each turn); it goes out as
//! an `AcpUpdate` event and is stored in the open transcript. Nothing here
//! runs on its own: no timers, no tasks.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use cortadis_daemon_protocol::attach::{Attachment, Role};
use cortadis_daemon_protocol::events::Event;
use cortadis_daemon_protocol::rpc::{RpcError, codes};
use serde_json::{Value, json};

use crate::agents::now_unix;
use crate::daemon::Daemon;

#[derive(Default)]
pub struct Attach {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    drivers: HashMap<String, Attachment>,
}

impl Attach {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn driver(&self, name: &str) -> Option<Attachment> {
        self.lock().drivers.get(name).cloned()
    }

    /// Forget an agent that was removed.
    pub fn forget(&self, name: &str) {
        self.lock().drivers.remove(name);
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

/// One ACP `SessionUpdate` of `name`'s session `session`: stored in the
/// transcript by [`crate::transcript::observe`] and sent as an `AcpUpdate`
/// event. Redacted like the session log.
pub fn record(d: &Daemon, name: &str, session: u64, turn: Option<u64>, update: Value) {
    if private_update(&update) {
        return;
    }
    let text = update.to_string();
    let update = match d.redact.apply(&text) {
        std::borrow::Cow::Borrowed(_) => update,
        std::borrow::Cow::Owned(s) => serde_json::from_str(&s).unwrap_or(Value::Null),
    };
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
        crate::transcript::replay(d, name)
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
