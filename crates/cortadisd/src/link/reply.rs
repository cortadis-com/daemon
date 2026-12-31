//! Collecting the agent's reply and posting it: pass detection, formatting,
//! truncation, working status, and turn outcome logging.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use cortadis_daemon_protocol::events::OutputStream;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::Link;
use super::connection::Ws;
use super::intake::Item;
use super::util::{one_line, str_of, truncate};
use crate::daemon::Daemon;

/// Typing renews at most this often per agent.
pub(super) const TYPING_EVERY: Duration = Duration::from_secs(3);
pub(super) const MAX_STATUS: usize = 120;
/// A room reply longer than this (characters) is cut at a line, well under
/// the server's 64 KiB message body.
pub(super) const MAX_REPLY: usize = 16_000;

/// Reply lines, typing throttle, and passes for the current turn.
#[derive(Default)]
pub(super) struct Turns {
    /// The agent's reply lines since its last tool call in the turn, as the
    /// harness wrote them (blank lines, indentation and fences included).
    replies: HashMap<String, Vec<String>>,
    typed: HashMap<String, Instant>,
    /// Local agents that called `pass` in the current turn.
    passed: HashSet<String>,
}

/// A reply of exactly this (its last line) is a pass, for harnesses without tools.
pub const PASS: &str = "PASS";
/// The session line the MCP proxy writes when the agent calls `pass`.
pub const PASS_LINE: &str = "-- pass";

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

impl Link {
    pub(super) fn push_reply(&mut self, name: String, line: String) {
        self.turns.replies.entry(name).or_default().push(line);
    }

    pub(super) fn clear_reply(&mut self, name: &str) {
        self.turns.replies.remove(name);
    }

    pub(super) fn note_turn_pass(&mut self, name: String) {
        self.turns.passed.insert(name);
    }

    pub(super) fn reset_turn(&mut self, name: &str) {
        self.turns.replies.remove(name);
        self.turns.passed.remove(name);
    }

    pub(super) fn take_turn(&mut self, name: &str) -> (String, Option<&'static str>) {
        let reply = reply_text(&self.turns.replies.remove(name).unwrap_or_default());
        let pass = if self.turns.passed.remove(name) {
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
        (reply, pass)
    }

    /// The agent's working status in the room of the work it is on.
    pub(super) async fn progress(&mut self, ws: &mut Option<Ws>, local: &str, line: &str) {
        let Some(it) = self.active_item(local) else {
            return;
        };
        let (agent, room) = (it.agent.clone(), it.room.clone());
        let now = Instant::now();
        if self
            .turns
            .typed
            .get(local)
            .is_some_and(|t| now.duration_since(*t) < TYPING_EVERY)
        {
            return;
        }
        self.turns.typed.insert(local.to_string(), now);
        self.send_as(
            ws,
            &agent,
            json!({"op": "typing", "room": room, "text": truncate(line, MAX_STATUS)}),
        )
        .await;
    }

    /// The turn for a piece of room work ended: report it, without the
    /// transcript. `pass` says how the agent passed, if it did.
    pub(super) async fn done(
        &mut self,
        it: Item,
        stop_reason: &str,
        reply: &str,
        pass: Option<&str>,
    ) {
        let room_name = self.room_name(&it.local, &it.room);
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
        let handle = self.handle_of(&it.local);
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
    pub(super) async fn post_text(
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
    pub(super) async fn post(
        &self,
        agent: &str,
        room: &str,
        draft: Value,
    ) -> Result<String, String> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
