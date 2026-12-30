//! Rooms are addressed as `#name` or by ID (`room_...`) everywhere, and principals are
//! shown by handle when the CLI can learn it.

use crate::api::{self, Api};
use crate::ui;
use anyhow::{Context, bail};
use rtp::{Content, Envelope, MessageType, RoomId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomSummary {
    pub id: RoomId,
    pub name: String,
    #[serde(default)]
    pub unread: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoomRef {
    Id(RoomId),
    Name(String),
}

impl RoomRef {
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let raw = raw.trim();
        if let Ok(id) = raw.parse::<RoomId>() {
            return Ok(Self::Id(id));
        }
        let name = raw.strip_prefix('#').unwrap_or(raw);
        if name.is_empty() {
            bail!("name a room as #name or by its room_ ID");
        }
        Ok(Self::Name(name.to_owned()))
    }

    /// The room's ID, matching a name exactly first and then ignoring case.
    pub fn find(&self, rooms: &[RoomSummary]) -> anyhow::Result<RoomId> {
        match self {
            Self::Id(id) => Ok(id.clone()),
            Self::Name(name) => rooms
                .iter()
                .find(|r| r.name == *name)
                .or_else(|| rooms.iter().find(|r| r.name.eq_ignore_ascii_case(name)))
                .map(|r| r.id.clone())
                .with_context(|| format!("no room named #{name} among your rooms")),
        }
    }
}

pub async fn list(api: &Api) -> anyhow::Result<Vec<RoomSummary>> {
    let resp = api.get("/rooms").await?;
    Ok(serde_json::from_value(Value::Array(api::list(
        &resp, "rooms",
    )))?)
}

/// Resolve `#name` or an ID to a room ID and its display name.
pub async fn resolve(api: &Api, raw: &str) -> anyhow::Result<(RoomId, String)> {
    let room = RoomRef::parse(raw)?;
    let rooms = list(api).await?;
    let id = room.find(&rooms)?;
    let name = rooms
        .iter()
        .find(|r| r.id == id)
        .map_or_else(|| id.to_string(), |r| r.name.clone());
    Ok((id, name))
}

/// A room's members as the API returns them.
pub async fn members(api: &Api, room: &RoomId) -> anyhow::Result<Vec<Value>> {
    let resp = api.get(&format!("/rooms/{room}/members")).await?;
    Ok(api::list(&resp, "members"))
}

/// Principal ID to handle, learned from `/me` and room member lists.
#[derive(Debug, Default, Clone)]
pub struct Names(HashMap<String, String>);

impl Names {
    pub fn insert(&mut self, id: &str, handle: &str) {
        if !id.is_empty() && !handle.is_empty() {
            self.0.insert(id.to_owned(), at(handle));
        }
    }

    /// Learn a room's member handles. Best effort: an older API has no members route.
    pub async fn learn_room(&mut self, api: &Api, room: &RoomId) {
        if let Ok(members) = members(api, room).await {
            for m in &members {
                let id = ["id", "principal_id", "principal"]
                    .iter()
                    .map(|k| api::str_of(m, k))
                    .find(|v| !v.is_empty())
                    .unwrap_or_default();
                self.insert(id, api::str_of(m, "handle"));
            }
        }
    }

    pub fn of(&self, id: &str) -> String {
        self.0.get(id).cloned().unwrap_or_else(|| id.to_owned())
    }
}

/// `@handle`, adding the `@` if missing.
pub fn at(handle: &str) -> String {
    if handle.starts_with('@') {
        handle.to_owned()
    } else {
        format!("@{handle}")
    }
}

/// The text of a text or event message, else its summary.
pub fn text_of(msg: &Envelope) -> String {
    match Content::from_parts(msg.kind, msg.body.clone()) {
        Ok(Content::Text(t)) => t.text,
        Ok(Content::Event(e)) => e.text,
        _ => msg.summary.clone(),
    }
}

/// One line per message: `12:01 @ada: hello`.
pub fn render(msg: &Envelope, names: &Names) -> String {
    let at = ui::muted(msg.at.with_timezone(&chrono::Local).format("%H:%M"));
    let from = ui::handle(&names.of(msg.from.as_str()));
    let untrusted = if msg.trust == rtp::Trust::Untrusted {
        format!(" {}", ui::paint(ui::ERR, "[untrusted]"))
    } else {
        String::new()
    };
    match msg.kind {
        MessageType::Event => format!(
            "{at} {}",
            ui::muted(format!("{} {}", ui::sym::EVENT, text_of(msg)))
        ),
        MessageType::Text => format!("{at} {from}{untrusted} {}", text_of(msg)),
        MessageType::Action => format!("{at} {from} {}", ui::muted(&msg.summary)),
        MessageType::Block => {
            let block = api::str_of(&msg.body, "block");
            let tag = ui::paint(ui::STRONG, format!("{} {block}", ui::sym::BLOCK));
            let mut line = format!("{at} {from}{untrusted} {tag} {}", msg.summary);
            if block == "approval" {
                let state = msg
                    .state
                    .as_ref()
                    .map(|s| api::str_of(s, "state"))
                    .unwrap_or("pending");
                let state_style = match state {
                    "pending" => ui::WARN,
                    "approved" => ui::OK,
                    _ => ui::ERR,
                };
                line.push_str(&format!(" {}", ui::paint(state_style, state)));
                if state == "pending" {
                    line.push_str(&format!(
                        " {} {}",
                        ui::muted("·"),
                        ui::cmd(&format!("cortadis approve {}", msg.id))
                    ));
                }
            }
            line
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(name: &str) -> RoomSummary {
        RoomSummary {
            id: RoomId::new(),
            name: name.into(),
            unread: 0,
        }
    }

    #[test]
    fn ids_pass_through_and_names_drop_the_hash() {
        let id = RoomId::new();
        assert_eq!(
            RoomRef::parse(id.as_str()).unwrap(),
            RoomRef::Id(id.clone())
        );
        assert_eq!(RoomRef::parse("#eng").unwrap(), RoomRef::Name("eng".into()));
        assert_eq!(RoomRef::parse("eng").unwrap(), RoomRef::Name("eng".into()));
        assert!(RoomRef::parse("#").is_err());
        assert!(RoomRef::parse("  ").is_err());
    }

    #[test]
    fn find_prefers_exact_name_then_ignores_case() {
        let rooms = vec![room("Eng"), room("eng"), room("design")];
        let exact = RoomRef::Name("Eng".into()).find(&rooms).unwrap();
        assert_eq!(exact, rooms[0].id);
        let exact = RoomRef::Name("eng".into()).find(&rooms).unwrap();
        assert_eq!(exact, rooms[1].id);
        let loose = RoomRef::Name("DESIGN".into()).find(&rooms).unwrap();
        assert_eq!(loose, rooms[2].id);
        assert!(RoomRef::Name("ops".into()).find(&rooms).is_err());
    }

    #[test]
    fn an_id_needs_no_lookup() {
        let id = RoomId::new();
        assert_eq!(RoomRef::Id(id.clone()).find(&[]).unwrap(), id);
    }
}
