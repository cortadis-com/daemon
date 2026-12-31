//! Room messages to prompts: listen rules, batching and debounce, origin,
//! the trust gate, the agent-loop cap, and drop logging.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use cortadis_daemon_protocol::agent::{AgentInfo, Listen, Origin};
use cortadis_daemon_protocol::events::OutputStream;
use cortadis_daemon_protocol::rpc::codes;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::Link;
use super::connection::Ws;
use super::reply::PASS;
use super::util::{one_line, str_of, truncate};
use crate::agents::{Prompt, WorkItem};

/// Heard messages wait this long after the last one before they are prompted.
pub const DEBOUNCE: Duration = Duration::from_secs(2);
/// ... but no longer than this after the first one.
pub(super) const MAX_DEBOUNCE: Duration = Duration::from_secs(10);
/// Agent messages in a row (no person in between) still heard; later ones are
/// not, unless they mention the agent.
pub const MAX_AGENT_STREAK: u32 = 3;
/// Messages kept per room for context, and how many a prompt shows.
pub(super) const RECENT: usize = 12;
pub(super) const CONTEXT: usize = 5;
/// Heard messages in one prompt; older ones in a long backlog are skipped.
pub(super) const MAX_BATCH: usize = 20;
pub(super) const MAX_LINE: usize = 500;

/// Heard-room state: context, batches, backfill, work items, trust drops.
#[derive(Default)]
pub(super) struct Intake {
    items: HashMap<String, Item>,
    /// (local agent, room) -> what it heard there.
    ears: HashMap<(String, String), Ear>,
    /// (local agent, room) subscribed from scratch: the backfill is history,
    /// context only.
    backfill: HashSet<(String, String)>,
    /// Trust decision ID -> (room, sender), to log the ones denied.
    approvals: HashMap<String, (String, String)>,
}

/// A piece of room work in a session.
pub(super) struct Item {
    pub(super) local: String,
    pub(super) agent: String,
    pub(super) room: String,
    pub(super) request: Option<String>,
    pub(super) title: String,
    /// Heard, not addressed: no working status in the room, and nothing
    /// posted if it cannot start.
    pub(super) quiet: bool,
}

/// A room message the agent heard without being addressed.
pub(super) struct Heard {
    pub(super) id: String,
    pub(super) by: String,
    pub(super) words: String,
    pub(super) origin: Origin,
    /// It @-mentions someone else: said to them, not the room.
    pub(super) to_others: bool,
}

/// What an agent hears in one room.
#[derive(Default)]
pub(super) struct Ear {
    /// (message ID, "@who: words"), oldest first, for context.
    pub(super) recent: VecDeque<(String, String)>,
    /// Agent text messages since a person last spoke.
    pub(super) agent_streak: u32,
    /// Heard messages not prompted yet.
    pub(super) batch: Vec<Heard>,
    pub(super) skipped: usize,
    pub(super) first_at: Option<Instant>,
    /// When the batch is prompted; None while it waits for the turn to end.
    pub(super) due: Option<Instant>,
}

impl Ear {
    pub(super) fn remember(&mut self, id: &str, line: String) {
        self.recent.push_back((id.to_string(), line));
        while self.recent.len() > RECENT {
            self.recent.pop_front();
        }
    }

    /// The last few messages before `before` (a message ID), oldest first.
    pub(super) fn context(&self, before: &str) -> Vec<String> {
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

impl Link {
    pub(super) fn mark_backfill(&mut self, local: &str, room: &str) {
        self.intake
            .backfill
            .insert((local.to_string(), room.to_string()));
    }

    pub(super) fn clear_backfill(&mut self, local: String, room: String) {
        self.intake.backfill.remove(&(local, room));
    }

    pub(super) fn take_item(&mut self, id: &str) -> Option<Item> {
        self.intake.items.remove(id)
    }

    pub(super) fn item(&self, id: &str) -> Option<&Item> {
        self.intake.items.get(id)
    }

    pub(super) fn active_item(&self, local: &str) -> Option<&Item> {
        self.intake
            .items
            .values()
            .find(|i| i.local == local && !i.quiet)
    }

    pub(super) fn note_trust_ask(
        &mut self,
        decision: &cortadis_daemon_protocol::decision::Decision,
    ) {
        if decision.kind == cortadis_daemon_protocol::decision::DecisionKind::Trust
            && let Some(room) = &decision.context.room
        {
            let by = decision.context.requested_by.clone().unwrap_or_default();
            self.intake
                .approvals
                .insert(decision.id.clone(), (room.clone(), by));
        }
    }

    pub(super) fn note_trust_resolved(&mut self, id: &str, agent: &str, allowed: bool) {
        if let Some((room, by)) = self.intake.approvals.remove(id)
            && !allowed
        {
            let why = format!("trust refused ({id} not allowed)");
            self.dropped(agent, &room, &by, &why);
        }
    }

    pub(super) async fn on_request(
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
        match self.remember_request(&local, &id) {
            None => return,
            Some(true) => {
                // Already a prompt: just make sure the server knows.
                self.send_as(ws, agent, json!({"op": "delivered", "request": id}))
                    .await;
                return;
            }
            Some(false) => {}
        }
        let room = str_of(&req, "room").to_string();
        let room_name = self.room_label(&local, &room);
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
        self.intake.items.insert(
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

    /// One line in the daemon log and in the agent's session log.
    pub(super) fn note(&self, local: &str, level: log::Level, line: &str) {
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
    pub(super) fn dropped(&self, local: &str, room: &str, by: &str, why: &str) {
        let room_name = self.room_name(local, room);
        let by = if by.is_empty() { "unknown sender" } else { by };
        self.note(
            local,
            log::Level::Info,
            &format!("dropped message from {by} in #{room_name}: {why}"),
        );
    }

    pub(super) async fn prompt(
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
            let Some(it) = self.intake.items.remove(&item) else {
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

    pub(super) async fn on_message(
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
        if !self.see_seq(&local, &room, seq) {
            return;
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
        let ear = self.intake.ears.entry(key.clone()).or_default();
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
            if self.is_card(&target) {
                self.on_card_answer(&target, &m, origin).await;
            }
            return;
        }
        // A reply to this agent's plan or question card: the plan's changes,
        // the question's answer. While it waits only the owner's counts;
        // afterwards others' replies are ordinary messages.
        let target = str_of(&m, "correlation_id").to_string();
        if kind == "text" && self.is_card_reply(&target, agent, origin) {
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
        let handle = self.handle_of(&local);
        // Its name, handle or harness in the words ("Claude Code, can you
        // hear me") is a mention too; from other agents only while they are
        // still heard, so two agents naming each other cannot loop.
        let named = names_it(&words, &names_of(&info, &handle))
            && !(from_agent && streak > MAX_AGENT_STREAK);
        let mentioned = mentions.contains(&agent) || named;
        let to_others = !mentions.is_empty();
        let room_name = self.room_name(&local, &room);
        let _ = ws;

        if mentioned {
            // Heard messages still waiting are in the context now.
            let ear = self.intake.ears.get_mut(&key).expect("inserted above");
            ear.batch.clear();
            ear.skipped = 0;
            ear.first_at = None;
            ear.due = None;
            let context = ear.context(&msg_id);
            let id = format!("mention:{msg_id}");
            self.intake.items.insert(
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
        if self.intake.backfill.contains(&key) {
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
        let ear = self.intake.ears.get_mut(&key).expect("inserted above");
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
    pub(super) fn next_due(&self) -> Option<Instant> {
        self.intake.ears.values().filter_map(|e| e.due).min()
    }

    /// Prompt the heard batches that are due, unless their agent is mid-turn:
    /// those wait for the turn to end.
    pub(super) async fn flush_due(&mut self) {
        let now = Instant::now();
        let due: Vec<(String, String)> = self
            .intake
            .ears
            .iter()
            .filter(|(_, e)| e.due.is_some_and(|t| t <= now))
            .map(|(k, _)| k.clone())
            .collect();
        for key in due {
            let info = self.d.agents.info(&key.0).ok();
            if !info.as_ref().is_some_and(running) {
                // Stopped meanwhile: the batch stays as context only.
                if let Some(e) = self.intake.ears.get_mut(&key) {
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
                if let Some(e) = self.intake.ears.get_mut(&key) {
                    e.due = None;
                }
                continue;
            }
            self.hear(&key).await;
        }
    }

    /// The agent's turn ended (or its session did): its waiting batches go now.
    pub(super) fn release(&mut self, local: &str) {
        let now = Instant::now();
        for ((l, _), e) in self.intake.ears.iter_mut() {
            if l == local && !e.batch.is_empty() && e.due.is_none() {
                e.due = Some(now);
            }
        }
    }

    /// One prompt for everything the agent heard in a room since it last did.
    pub(super) async fn hear(&mut self, key: &(String, String)) {
        let (local, room) = key;
        log::debug!("cortadis link: {local}: prompting what it heard in {room}");
        let Some(agent) = self.agent_id(local) else {
            return;
        };
        let room_name = self.room_name(local, room);
        let Some(ear) = self.intake.ears.get_mut(key) else {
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
        let Some(ear) = self.intake.ears.get(key) else {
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
        self.intake.items.insert(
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
    pub(super) async fn only_agent_in(&self, agent: &str, room: &str) -> bool {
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
