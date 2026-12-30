//! Rooms and messages: `rooms`, `send`, `read` and line-mode `chat`.

use crate::Ctx;
use crate::api::{self, Api};
use crate::rooms::{self, Names};
use crate::socket;
use crate::ui;
use rtp::{Envelope, RoomId};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

pub async fn list_rooms(ctx: &Ctx) -> anyhow::Result<()> {
    let rooms = rooms::list(&ctx.person()?).await?;
    ctx.output(&serde_json::to_value(&rooms)?, || {
        if rooms.is_empty() {
            crate::out!(
                "{}",
                ui::info(format!(
                    "No rooms yet. Create one with {}.",
                    ui::cmd("cortadis rooms create <name>")
                ))
            );
        }
        for r in &rooms {
            // Pad before painting: escape codes would otherwise count toward the width.
            let unread = if r.unread > 0 {
                format!(
                    "  {}",
                    ui::paint(ui::WARN, format!("{} {} unread", ui::sym::UNREAD, r.unread))
                )
            } else {
                String::new()
            };
            crate::out!(
                "{} {}{unread}",
                ui::paint(ui::ROOM, format!("#{:<24}", r.name)),
                ui::muted(&r.id)
            );
        }
    })
}

pub async fn create_room(ctx: &Ctx, name: &str, topic: Option<String>) -> anyhow::Result<()> {
    let name = name.trim_start_matches('#');
    let mut body = json!({ "name": name });
    if let Some(topic) = topic {
        body["topic"] = json!(topic);
    }
    let room = ctx.person()?.post("/rooms", body).await?;
    ctx.output(&room, || {
        crate::out!(
            "{}",
            ui::ok(format!(
                "Created {} {}",
                ui::room(name),
                ui::muted(api::str_of(&room, "id"))
            ))
        );
    })
}

pub async fn add_member(
    ctx: &Ctx,
    room: &str,
    handle: &str,
    role: Option<String>,
) -> anyhow::Result<()> {
    let api = ctx.person()?;
    let (id, name) = rooms::resolve(&api, room).await?;
    let handle = rooms::at(handle);
    let mut body = json!({ "handle": handle });
    if let Some(role) = role {
        body["role"] = json!(role);
    }
    let added = api.post(&format!("/rooms/{id}/members"), body).await?;
    ctx.output(&added, || {
        crate::out!(
            "{}",
            ui::ok(format!(
                "Added {} to {}",
                ui::handle(&handle),
                ui::room(&name)
            ))
        )
    })
}

pub async fn send(ctx: &Ctx, room: &str, text: &str) -> anyhow::Result<()> {
    let api = ctx.person()?;
    let (id, name) = rooms::resolve(&api, room).await?;
    let sent = post_text(&api, &id, text).await?;
    ctx.output(&sent, || {
        crate::out!(
            "{}",
            ui::ok(format!(
                "Sent to {} {}",
                ui::room(&name),
                ui::muted(api::str_of(&sent, "id"))
            ))
        );
    })
}

pub async fn post_text(api: &Api, room: &RoomId, text: &str) -> anyhow::Result<Value> {
    let body = json!({
        "type": "text",
        "body": { "text": text },
        "client_id": ulid::Ulid::new().to_string(),
    });
    api.post(&format!("/rooms/{room}/messages"), body).await
}

/// A room's newest `limit` messages, oldest first.
pub async fn latest(api: &Api, room: &RoomId, limit: i64) -> anyhow::Result<Vec<Envelope>> {
    let resp = api
        .get(&format!("/rooms/{room}/messages?limit={limit}"))
        .await?;
    Ok(serde_json::from_value(Value::Array(api::list(
        &resp, "messages",
    )))?)
}

/// Handles for everyone in the room, plus the signed-in person.
pub async fn names_for(api: &Api, room: &RoomId) -> Names {
    let mut names = Names::default();
    if let Ok(me) = api.get("/me").await {
        names.insert(api::str_of(&me, "id"), api::str_of(&me, "handle"));
    }
    names.learn_room(api, room).await;
    names
}

pub async fn read(ctx: &Ctx, room: &str, limit: i64) -> anyhow::Result<()> {
    let api = ctx.person()?;
    let (id, _) = rooms::resolve(&api, room).await?;
    let messages = latest(&api, &id, limit).await?;
    let names = if ctx.json {
        Names::default()
    } else {
        names_for(&api, &id).await
    };
    ctx.output(&serde_json::to_value(&messages)?, || {
        for m in &messages {
            crate::out!("{}", rooms::render(m, &names));
        }
    })
}

pub async fn chat(ctx: &Ctx, room: &str) -> anyhow::Result<()> {
    let api = ctx.person()?;
    let (id, name) = rooms::resolve(&api, room).await?;
    // A person at a terminal gets the full-screen room; agents, pipes and --json get
    // the line-per-message stream.
    use std::io::IsTerminal;
    if !ctx.json && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        let server = ctx
            .api_url
            .split("://")
            .nth(1)
            .unwrap_or(&ctx.api_url)
            .to_owned();
        return crate::tui::run(
            &api,
            &id,
            &name,
            &server,
            &ctx.socket_url,
            &ctx.person_token()?,
        )
        .await;
    }
    if !ctx.json {
        crate::err!(
            "{} {}",
            ui::room(&name),
            ui::muted("Type a line and press Enter to send; Ctrl-D to leave.")
        );
    }
    live(ctx, &api, &id, Input::Chat).await
}

/// Where stdin lines go while streaming a room.
pub enum Input {
    /// Sent to the room over the socket.
    Chat,
    /// Interjected into a task's thread.
    Interject(String),
}

/// Print the latest history, then stream the room live until stdin closes. With
/// `--json`, each message is one JSON line.
pub async fn live(ctx: &Ctx, api: &Api, room: &RoomId, input: Input) -> anyhow::Result<()> {
    let names = names_for(api, room).await;
    let history = latest(api, room, 50).await?;
    let mut last = history.last().and_then(|m| m.seq);
    for m in &history {
        print_message(ctx, m, &names)?;
    }

    let token = ctx.person_token()?;
    let mut ws = socket::connect(&ctx.socket_url, &token).await?;
    ws.subscribe(room.as_str(), last).await?;
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let mut stdin_open = true;
    loop {
        tokio::select! {
            line = stdin.next_line(), if stdin_open => match line? {
                Some(line) if line.trim().is_empty() => {}
                Some(line) => match &input {
                    Input::Chat => {
                        ws.send_text(room.as_str(), &line).await?;
                    }
                    Input::Interject(task) => {
                        let body = json!({ "text": line });
                        if let Err(err) = api.post(&format!("/tasks/{task}/interject"), body).await {
                            crate::err!("{}", ui::error(err));
                        }
                    }
                },
                None => {
                    stdin_open = false;
                    if matches!(input, Input::Chat) {
                        return Ok(());
                    }
                }
            },
            frame = ws.next() => {
                let Some(frame) = frame else {
                    anyhow::bail!("the socket closed");
                };
                let frame = frame?;
                match api::str_of(&frame, "op") {
                    "event" => {
                        let msg: Envelope = serde_json::from_value(frame["message"].clone())?;
                        if msg.room == *room && msg.seq > last {
                            last = msg.seq;
                            print_message(ctx, &msg, &names)?;
                        }
                    }
                    "error" => crate::err!(
                        "{}",
                        ui::error(format!(
                            "{} {}",
                            api::str_of(&frame, "message"),
                            ui::muted(format!("({})", api::str_of(&frame, "code")))
                        ))
                    ),
                    "unsubscribed" => anyhow::bail!("removed from the room"),
                    _ => {}
                }
            }
        }
    }
}

fn print_message(ctx: &Ctx, msg: &Envelope, names: &Names) -> anyhow::Result<()> {
    if ctx.json {
        println!("{}", serde_json::to_string(msg)?);
    } else {
        crate::out!("{}", rooms::render(msg, names));
    }
    Ok(())
}
