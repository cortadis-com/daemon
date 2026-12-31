//! Find-or-create Cortadis agents, agent tokens in the keychain, machine
//! binding, persisted link state, and room membership sync.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use cortadis_daemon_protocol::agent::{AgentInfo, CortadisAgent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Link;
use super::connection::{NOT_SIGNED_IN, Settings, Ws, host_of, person_token};
use super::util::str_of;
use crate::daemon::Daemon;

/// Per-agent link records, attach state, and machine binding.
pub(super) struct Identity {
    state: State,
    /// Agent ID -> local name, while attached.
    attached: HashMap<String, String>,
    /// Agents whose attach was refused because they are bound elsewhere.
    elsewhere: HashMap<String, String>,
    /// Agents that already had their token re-minted once this connection.
    reminted: Vec<String>,
    /// Local agents whose `attach` is sent and not answered yet.
    pending: HashSet<String>,
}

impl Identity {
    pub(super) fn new(state: State) -> Self {
        Self {
            state,
            attached: HashMap::new(),
            elsewhere: HashMap::new(),
            reminted: Vec::new(),
            pending: HashSet::new(),
        }
    }
}

/// Handled request IDs kept per agent.
const KEEP_HANDLED: usize = 2000;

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

#[derive(Serialize, Deserialize, Default)]
pub(super) struct State {
    /// The server this state is for; anything else starts over.
    #[serde(default)]
    pub(super) api: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) machine: Option<String>,
    /// By local agent name.
    #[serde(default)]
    pub(super) agents: BTreeMap<String, Linked>,
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub(super) struct Linked {
    /// The Cortadis agent ID and handle.
    pub(super) id: String,
    pub(super) handle: String,
    /// Room ID -> the last `seq` seen.
    #[serde(default)]
    pub(super) rooms: BTreeMap<String, i64>,
    /// Room ID -> name, for messages.
    #[serde(default)]
    pub(super) names: BTreeMap<String, String>,
    /// Requests already turned into prompts, oldest first.
    #[serde(default)]
    pub(super) handled: VecDeque<String>,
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

pub(super) fn state_path(d: &Daemon) -> std::path::PathBuf {
    d.paths.state_dir().join("link.json")
}

pub(super) fn load_state(d: &Daemon, api: &str) -> State {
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

impl Link {
    pub(super) fn save(&self) {
        let text = serde_json::to_string_pretty(&self.identity.state).unwrap_or_default();
        let path = state_path(&self.d);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(tmp, path);
        }
    }

    pub(super) fn token_key(&self, agent: &str) -> String {
        token_key(self.api_url(), agent)
    }

    /// The agent's token: the keychain's, or a new one minted with the owner's
    /// sign-in and put there. Never logged.
    pub(super) async fn agent_token(&self, person: &str, agent: &str) -> Result<String, String> {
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

    pub(super) fn token_of(&self, agent: &str) -> Option<String> {
        self.d.secrets.get(&self.token_key(agent)).ok().flatten()
    }

    /// The local agents the link acts for: every agent bound here, rooms or
    /// not (each one is a Cortadis agent).
    pub(super) fn linkable(&self) -> Vec<AgentInfo> {
        self.d
            .agents
            .list(true)
            .into_iter()
            .filter(|a| a.machine == self.d.machine)
            .collect()
    }

    pub(super) async fn attach_all(&mut self, ws: &mut Option<Ws>) {
        self.identity.reminted.clear();
        for a in self.linkable() {
            if let Err(e) = self.attach(ws, &a).await {
                log::warn!("cortadis link: agent {}: {e}", a.spec.name);
                if self.d.account.signed_out() {
                    break;
                }
            }
        }
    }

    /// The link's record for a local agent, by the Cortadis agent the daemon
    /// has for it (carried over a rename).
    pub(super) fn linked_as(&mut self, name: &str, c: &CortadisAgent) -> Linked {
        if let Some(l) = self.identity.state.agents.get_mut(name)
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
            .identity
            .state
            .agents
            .iter()
            .find(|(_, l)| l.id == c.id)
            .map(|(n, _)| n.clone());
        let mut l = prior
            .and_then(|n| self.identity.state.agents.remove(&n))
            .unwrap_or_default();
        l.id = c.id.clone();
        l.handle = c.handle.clone();
        self.identity
            .state
            .agents
            .insert(name.to_string(), l.clone());
        self.save();
        l
    }

    /// Make sure a local agent is a Cortadis agent, make sure it has a token,
    /// and attach it. An agent from before every agent was linked is found
    /// or created by name now and added to its spec's rooms; from then on the
    /// server's membership is the source of truth for its rooms.
    pub(super) async fn attach(
        &mut self,
        ws: &mut Option<Ws>,
        a: &AgentInfo,
    ) -> Result<(), String> {
        let name = a.spec.name.clone();
        let person = person_token(self.api_url()).ok_or(NOT_SIGNED_IN)?;
        let linked = match (&a.cortadis, self.identity.state.agents.get(&name).cloned()) {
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
                        self.identity.state.agents.insert(name.clone(), l.clone());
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
        self.identity.pending.insert(name);
        self.send(
            ws,
            json!({"op": "attach", "agent": linked.id, "token": token}),
        )
        .await;
        Ok(())
    }

    /// The agent's rooms on Cortadis, which are its rooms: the spec follows.
    pub(super) async fn resolve_rooms(&mut self, local: &str) -> Vec<String> {
        let Some(l) = self.identity.state.agents.get(local).cloned() else {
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
    pub(super) fn sync_rooms(&mut self, local: &str, rooms: &[(String, String)]) -> Vec<String> {
        let Some(e) = self.identity.state.agents.get_mut(local) else {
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
    pub(super) async fn join_rooms(
        &self,
        person: &str,
        local: &str,
        handle: &str,
        want: &[String],
    ) {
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
    pub(super) async fn subscribe_all(&mut self, ws: &mut Option<Ws>, local: &str) {
        let ids = self.resolve_rooms(local).await;
        let Some(l) = self.identity.state.agents.get(local).cloned() else {
            return;
        };
        for id in ids {
            let after = l.rooms.get(&id).copied().unwrap_or(0);
            if after == 0 {
                self.mark_backfill(local, &id);
            }
            self.send_as(
                ws,
                &l.id,
                json!({"op": "subscribe", "room": id, "after": after}),
            )
            .await;
        }
    }

    pub(super) fn local_of(&self, agent: &str) -> Option<String> {
        self.identity.attached.get(agent).cloned().or_else(|| {
            self.identity
                .state
                .agents
                .iter()
                .find(|(_, l)| l.id == agent)
                .map(|(n, _)| n.clone())
        })
    }

    pub(super) async fn on_error(
        &mut self,
        ws: &mut Option<Ws>,
        agent: Option<String>,
        frame: &Value,
    ) {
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
            self.identity.pending.remove(&local);
        }
        match (op, code) {
            ("attach", "conflict") => {
                log::warn!("cortadis link: {local} is bound to another machine: {msg}");
                self.identity.elsewhere.insert(local, msg.to_string());
            }
            ("attach", "unauthenticated" | "forbidden") => {
                self.reattach(ws, &agent, &local).await;
            }
            _ => log::debug!("cortadis link: {local}: {op} failed: {code} {msg}"),
        }
    }

    /// The agent's token stopped working: mint a new one, once per connection.
    pub(super) async fn reattach(&mut self, ws: &mut Option<Ws>, agent: &str, local: &str) {
        if self.identity.reminted.iter().any(|a| a == agent) {
            log::warn!("cortadis link: {local}: the server keeps refusing its token");
            return;
        }
        self.identity.reminted.push(agent.to_string());
        let _ = self.d.secrets.delete(&self.token_key(agent));
        if let Ok(info) = self.d.agents.info(local)
            && let Err(e) = self.attach(ws, &info).await
        {
            log::warn!("cortadis link: {local}: {e}");
        }
    }

    pub(super) fn handle_of(&self, local: &str) -> String {
        self.identity
            .state
            .agents
            .get(local)
            .map(|l| l.handle.clone())
            .unwrap_or_default()
    }

    pub(super) fn agent_id(&self, local: &str) -> Option<String> {
        self.identity.state.agents.get(local).map(|l| l.id.clone())
    }

    /// Record `seq` for this room. False when the message was already seen.
    /// A local agent with no link record still hears the message.
    pub(super) fn see_seq(&mut self, local: &str, room: &str, seq: i64) -> bool {
        let Some(l) = self.identity.state.agents.get_mut(local) else {
            return true;
        };
        let last = l.rooms.entry(room.to_string()).or_insert(0);
        if seq <= *last {
            return false;
        }
        *last = seq;
        self.save();
        true
    }

    /// Remember a request ID. `None` if the agent has no link record.
    /// `Some(true)` if it was already handled.
    pub(super) fn remember_request(&mut self, local: &str, id: &str) -> Option<bool> {
        let l = self.identity.state.agents.get_mut(local)?;
        if l.handled.iter().any(|h| h == id) {
            return Some(true);
        }
        l.handled.push_back(id.to_string());
        while l.handled.len() > KEEP_HANDLED {
            l.handled.pop_front();
        }
        Some(false)
    }

    pub(super) fn set_machine(&mut self, id: String) {
        if self.identity.state.machine.as_deref() != Some(&id) {
            self.identity.state.machine = Some(id);
            self.save();
        }
    }

    pub(super) fn clear_socket_agents(&mut self) {
        self.identity.attached.clear();
        self.identity.pending.clear();
    }

    pub(super) fn note_attached(&mut self, agent: String, local: String) {
        self.identity.elsewhere.remove(&local);
        self.identity.pending.remove(&local);
        self.identity.attached.insert(agent, local);
    }

    pub(super) fn take_attached(&mut self, agent: &str) -> Option<String> {
        self.identity.attached.remove(agent)
    }

    pub(super) fn attached_local_mut(&mut self, agent: &str) -> Option<&mut String> {
        self.identity.attached.get_mut(agent)
    }

    pub(super) fn is_attached(&self, agent: &str) -> bool {
        self.identity.attached.contains_key(agent)
    }

    pub(super) fn linked_id(&self, name: &str) -> Option<String> {
        self.identity.state.agents.get(name).map(|l| l.id.clone())
    }

    pub(super) fn attach_blocked(&self, name: &str) -> bool {
        self.identity.elsewhere.contains_key(name) || self.identity.pending.contains(name)
    }

    pub(super) fn room_labels(&self, name: &str) -> Vec<String> {
        self.identity
            .state
            .agents
            .get(name)
            .map(|l| l.names.values().cloned().collect())
            .unwrap_or_default()
    }

    pub(super) fn drop_pending(&mut self, name: &str) {
        self.identity.pending.remove(name);
        self.identity.elsewhere.remove(name);
    }

    pub(super) fn take_linked(&mut self, name: &str) -> Option<Linked> {
        self.identity.state.agents.remove(name)
    }

    pub(super) fn rooms_except(&self, local: &str, room: &str) -> Option<Vec<(String, String)>> {
        let l = self.identity.state.agents.get(local)?;
        Some(
            l.names
                .iter()
                .filter(|(id, _)| *id != room)
                .map(|(id, n)| (id.clone(), n.clone()))
                .collect(),
        )
    }

    pub(super) fn note_subscribed(&mut self, local: &str, room: String, seq: i64) {
        if let Some(l) = self.identity.state.agents.get_mut(local) {
            let last = l.rooms.entry(room).or_insert(0);
            *last = (*last).max(seq);
            self.save();
        }
    }

    pub(super) fn room_label(&self, local: &str, room: &str) -> Option<String> {
        self.identity
            .state
            .agents
            .get(local)
            .and_then(|l| l.names.get(room).cloned())
    }

    pub(super) fn room_name(&self, local: &str, room: &str) -> String {
        self.identity
            .state
            .agents
            .get(local)
            .and_then(|l| l.names.get(room).cloned())
            .unwrap_or_else(|| room.to_string())
    }
}
