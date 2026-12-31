//! Decision cards in rooms: approval, question and plan cards, the
//! approval card fields, and answers that settle a decision.

use std::collections::{HashMap, VecDeque};

use cortadis_daemon_protocol::agent::Origin;
use cortadis_daemon_protocol::decision::{Decision, DecisionAnswer, DecisionKind, plan};
use serde_json::{Value, json};

use super::Link;
use super::reply::MAX_REPLY;
use super::util::{collapse_ws, str_of, truncate};
use crate::agents::now_unix;
use crate::decisions;

/// Settled cards kept for late answers.
pub(super) const KEEP_SETTLED_CARDS: usize = 256;

/// Cards posted for daemon decisions, including recently settled ones.
#[derive(Default)]
pub(super) struct Cards {
    /// Card message ID -> card.
    open: HashMap<String, Card>,
    /// Decision ID -> card message ID.
    of_decision: HashMap<String, String>,
    /// Cards whose decision is settled, oldest first: kept a while so a late
    /// answer in the room hears who decided it and from where.
    settled: VecDeque<String>,
}

/// A card posted for a daemon decision.
struct Card {
    decision: String,
    kind: DecisionKind,
    local: String,
    agent: String,
    room: String,
}

/// A permission's card: the full command, a short line saying what it does
/// and where, and structured fields for clients that read them directly.
pub(super) fn approval_card(
    d: &Decision,
    agent: &str,
    machine: &str,
    workdir: &str,
    home: &str,
) -> Value {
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

pub(super) fn kind_of(d: &Decision) -> &'static str {
    match str_of(&d.context.extra, "tool_kind") {
        "execute" => "execute",
        "edit" | "delete" | "move" => "edit",
        "fetch" => "fetch",
        _ => "other",
    }
}

pub(super) fn show_workdir(workdir: &str, home: &str) -> String {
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

pub(super) const MAX_ACTION: usize = 60;

/// What a permission would do, in a few words: from the tool kind, else
/// from the harness's title.
pub(super) fn action_of(d: &Decision, workdir: &str, home: &str) -> String {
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

/// The files an ACP tool call touches: its locations, else its diffs, else
/// the path in its input.
pub(super) fn paths_of(call: &Value) -> Vec<String> {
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
pub(super) fn short_path(path: &str, workdir: &str, home: &str) -> String {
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
pub(super) const POLL_TEXT: usize = 200;
pub(super) const POLL_OPTIONS: std::ops::RangeInclusive<usize> = 2..=20;

pub(super) fn pollable(d: &Decision) -> bool {
    POLL_OPTIONS.contains(&d.options.len())
}

/// The option a reply names, by id or label.
pub(super) fn named_option(d: &Decision, reply: &str) -> Option<String> {
    let r = reply.trim().trim_end_matches('.').to_lowercase();
    d.options
        .iter()
        .find(|o| o.id.to_lowercase() == r || o.label.trim().to_lowercase() == r)
        .map(|o| o.id.clone())
}

/// A question's card body: a poll, or a text listing the options when a
/// poll cannot hold them.
pub(super) fn question_card(d: &Decision, at: &str) -> Value {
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

pub(super) fn pick(d: &Decision, approve: bool) -> Option<String> {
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

impl Link {
    pub(super) fn is_card(&self, id: &str) -> bool {
        self.cards.open.contains_key(id)
    }

    /// A text reply that should settle this agent's plan or question card.
    pub(super) fn is_card_reply(&self, card_id: &str, agent: &str, origin: Option<Origin>) -> bool {
        self.cards.open.get(card_id).is_some_and(|c| {
            c.agent == agent
                && matches!(c.kind, DecisionKind::Plan | DecisionKind::Question)
                && (origin == Some(Origin::Owner)
                    || self.cards.of_decision.contains_key(&c.decision))
        })
    }

    pub(super) async fn settle_card(&mut self, id: &str, answer: &DecisionAnswer) {
        if let Some(card_id) = self.cards.of_decision.remove(id) {
            self.cards.settled.push_back(card_id.clone());
            while self.cards.settled.len() > KEEP_SETTLED_CARDS {
                if let Some(old) = self.cards.settled.pop_front() {
                    self.cards.open.remove(&old);
                }
            }
            if let Some(card) = self.cards.open.get(&card_id)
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

    /// Someone answered a card in the room (approve, deny, vote, or a reply):
    /// settle the decision. The server lets only the owner or a moderator
    /// decide an approval; votes and replies count from the owner only.
    pub(super) async fn on_card_answer(
        &mut self,
        card_id: &str,
        m: &Value,
        origin: Option<Origin>,
    ) {
        let Some(card) = self.cards.open.get(card_id) else {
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
        let room_name = self.room_name(&card.local, &card.room);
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

    /// A decision during room work becomes a card there: an approval block
    /// for a permission or plan, a poll for a question with options, a text
    /// for a free-text question.
    pub(super) async fn card(&mut self, decision: Decision) {
        let Some(item) = decision.context.extra.get("item").and_then(Value::as_str) else {
            return;
        };
        let Some(it) = self.item(item) else {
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
                self.cards
                    .of_decision
                    .insert(decision.id.clone(), id.clone());
                self.cards.open.insert(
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
}
