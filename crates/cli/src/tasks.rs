//! `task run|ls|attach` and `approve`.

use crate::Ctx;
use crate::agents::agent_handle;
use crate::api::{self, Api};
use crate::chat::{self, Input};
use crate::rooms;
use crate::ui;
use anyhow::{Context, bail};
use rtp::{Envelope, MessageId, MessageType, RoomId};
use serde_json::{Value, json};

pub async fn run(ctx: &Ctx, agent: &str, prompt: &str, room: Option<&str>) -> anyhow::Result<()> {
    let api = ctx.person()?;
    let handle = agent_handle(agent, ctx.creds()?.handle.as_deref())?;
    let mut body = json!({ "agent": handle, "prompt": prompt });
    if let Some(room) = room {
        let (id, _) = rooms::resolve(&api, room).await?;
        body["room_id"] = json!(id);
    }
    let task = api.post("/tasks", body).await?;
    ctx.output(&task, || {
        let id = api::str_of(&task, "id");
        crate::out!(
            "{}\n{}",
            ui::ok(format!(
                "Started {} with {}",
                ui::paint(ui::STRONG, id),
                ui::handle(&handle)
            )),
            ui::info(format!(
                "Follow it with {}",
                ui::cmd(&format!("cortadis task attach {id}"))
            ))
        );
    })
}

pub async fn list(ctx: &Ctx) -> anyhow::Result<()> {
    let resp = ctx.person()?.get("/tasks").await?;
    let tasks = api::list(&resp, "tasks");
    ctx.output(&Value::Array(tasks.clone()), || {
        if tasks.is_empty() {
            crate::out!("{}", ui::info("No tasks."));
        }
        for t in &tasks {
            crate::out!("{}", task_line(t));
        }
    })
}

/// A mark for a task or step state.
fn step_mark(state: &str) -> String {
    match state {
        "done" | "succeeded" | "completed" => ui::paint(ui::OK, ui::sym::OK),
        "failed" | "error" | "cancelled" => ui::paint(ui::ERR, ui::sym::ERR),
        "running" | "active" | "in_progress" => ui::paint(ui::WARN, "◐"),
        _ => ui::paint(ui::MUTED, ui::sym::OFFLINE),
    }
}

fn status_style(state: &str) -> anstyle::Style {
    match state {
        "done" | "succeeded" | "completed" => ui::OK,
        "failed" | "error" | "cancelled" => ui::ERR,
        "running" | "active" | "in_progress" => ui::WARN,
        _ => ui::MUTED,
    }
}

fn task_line(t: &Value) -> String {
    let status = api::str_of(t, "status");
    let mut line = format!(
        "{} {} {} {}",
        step_mark(status),
        ui::muted(format!("{:<10}", api::str_of(t, "id"))),
        ui::paint(status_style(status), format!("{status:<8}")),
        api::str_of(t, "title"),
    );
    let detail = api::str_of(t, "detail");
    if !detail.is_empty() {
        line.push_str(&format!("  ({detail})"));
    }
    line
}

pub async fn attach(ctx: &Ctx, id: &str) -> anyhow::Result<()> {
    let api = ctx.person()?;
    let task = api.get(&format!("/tasks/{id}")).await?;
    let room: RoomId = api::str_of(&task, "room")
        .parse()
        .context("the task has no room")?;
    if ctx.json {
        println!("{}", serde_json::to_string(&task)?);
    } else {
        crate::out!("{}", task_line(&task));
        if let Some(steps) = task.get("steps").and_then(Value::as_array) {
            for s in steps {
                crate::out!(
                    "  {} {}",
                    step_mark(api::str_of(s, "state")),
                    api::str_of(s, "label")
                );
            }
        }
        crate::err!(
            "{}",
            ui::muted("Streaming the task's room. Type a line to interject; Ctrl-C to leave.")
        );
    }
    chat::live(ctx, &api, &room, Input::Interject(id.to_owned())).await
}

/// The newest pending approval for a task among a room's messages.
fn pending_approval(messages: &[Envelope], task: &str) -> Option<MessageId> {
    messages
        .iter()
        .rev()
        .filter(|m| m.kind == MessageType::Block)
        .filter(|m| api::str_of(&m.body, "block") == "approval")
        .filter(|m| api::str_of(&m.body, "task") == task)
        .find(|m| {
            m.state
                .as_ref()
                .is_none_or(|s| api::str_of(s, "state") == "pending")
        })
        .map(|m| m.id.clone())
}

async fn approval_for_task(api: &Api, task: &str) -> anyhow::Result<MessageId> {
    let t = api.get(&format!("/tasks/{task}")).await?;
    let room: RoomId = api::str_of(&t, "room")
        .parse()
        .context("the task has no room")?;
    let messages = chat::latest(api, &room, 200).await?;
    pending_approval(&messages, task).with_context(|| format!("{task} has no pending approval"))
}

pub async fn approve(ctx: &Ctx, id: &str) -> anyhow::Result<()> {
    let api = ctx.person()?;
    let message = match id.parse::<MessageId>() {
        Ok(message) => message,
        Err(_) if id.starts_with(MessageId::PREFIX) => bail!("{id} is not a valid message ID"),
        Err(_) => approval_for_task(&api, id).await?,
    };
    let done = api
        .post(
            &format!("/messages/{message}/actions"),
            json!({ "action": "approve" }),
        )
        .await?;
    ctx.output(&done, || {
        crate::out!("{}", ui::ok(format!("Approved {}", ui::muted(&message))))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use rtp::{PersonId, Principal, Trust};

    fn approval(task: &str, state: Option<&str>) -> Envelope {
        Envelope {
            v: 1,
            id: MessageId::new(),
            room: RoomId::new(),
            from: Principal::Person(PersonId::new()),
            from_handle: None,
            mentions: vec![],
            mention_handles: vec![],
            kind: MessageType::Block,
            correlation_id: None,
            thread_id: None,
            trust: Trust::Connected,
            client_id: None,
            seq: Some(1),
            at: Utc::now(),
            summary: "Approve: rm -rf build".into(),
            body: json!({ "block": "approval", "task": task, "command": "x", "body": "y" }),
            state: state.map(|s| json!({ "state": s })),
            streaming: false,
            session: None,
            session_link: None,
            quarantine: None,
        }
    }

    #[test]
    fn picks_the_newest_pending_approval_for_the_task() {
        let old = approval("t_1", Some("pending"));
        let done = approval("t_1", Some("approved"));
        let other = approval("t_2", None);
        let messages = vec![old.clone(), done, other];
        assert_eq!(pending_approval(&messages, "t_1"), Some(old.id));
        assert_eq!(pending_approval(&messages, "t_3"), None);
    }
}
