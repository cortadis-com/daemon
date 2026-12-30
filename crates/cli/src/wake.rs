//! Which messages wake an agent, for `agent up` and the `cortadis claude` listener alike.
//!
//! A person's text wakes every agent in the room; the agent decides whether to answer.
//! Another agent's message wakes it only when it @mentions it, so agents talking among
//! themselves don't pull in every agent in the room, turn after turn. Cards and system
//! lines wake whoever they mention. Mentions are the principal IDs the server resolved, so
//! nothing here matches text.

use rtp::{Envelope, MessageType, Principal};

pub fn wakes(msg: &Envelope, me: &str) -> bool {
    if msg.from.as_str() == me {
        return false;
    }
    let mentioned = msg.mentions.iter().any(|p| p.as_str() == me);
    match (&msg.from, msg.kind) {
        (Principal::Person(_), MessageType::Text) => true,
        (_, MessageType::Text | MessageType::Block | MessageType::Event) => mentioned,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtp::{AgentId, PersonId, RoomId};
    use serde_json::json;

    fn msg(from: &Principal, kind: &str, mentions: &[&Principal]) -> Envelope {
        serde_json::from_value(json!({
            "id": rtp::MessageId::new(),
            "room": RoomId::new(),
            "from": from,
            "type": kind,
            "trust": "connected",
            "at": "2026-12-07T09:00:00Z",
            "summary": "hi",
            "body": if kind == "block" { json!({ "block": "tools", "items": ["x"] }) } else { json!({ "text": "hi" }) },
            "mentions": mentions,
        }))
        .unwrap()
    }

    #[test]
    fn people_wake_everyone_and_agents_wake_whoever_they_mention() {
        let me = Principal::Agent(AgentId::new());
        let other = Principal::Agent(AgentId::new());
        let person = Principal::Person(PersonId::new());
        let id = me.as_str();

        assert!(wakes(&msg(&person, "text", &[]), id));
        assert!(
            !wakes(&msg(&other, "text", &[]), id),
            "agent chatter not for me"
        );
        assert!(wakes(&msg(&other, "text", &[&me]), id));
        assert!(!wakes(&msg(&person, "block", &[]), id));
        assert!(
            wakes(&msg(&other, "block", &[&me]), id),
            "a card that mentions me"
        );
        assert!(!wakes(&msg(&other, "event", &[]), id));
        assert!(wakes(&msg(&person, "event", &[&me]), id));
        assert!(!wakes(&msg(&me, "text", &[&me]), id), "never my own");
    }
}
