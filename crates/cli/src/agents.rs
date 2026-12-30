//! `agent create|ls|token|pause|resume|untaint` and `mcp add`. Agent tokens are minted with the
//! person's session and kept in the credentials file, keyed by handle.

use crate::Ctx;
use crate::api::{self, Api};
use crate::creds::{AgentCredential, Credentials};
use crate::ui;
use anyhow::{Context, bail};
use serde_json::{Value, json};

/// `@owner/name`. `@me/name` and a bare `name` mean one of your own agents.
pub fn agent_handle(raw: &str, me: Option<&str>) -> anyhow::Result<String> {
    let raw = raw.trim().trim_start_matches('@');
    let (owner, name) = match raw.split_once('/') {
        Some((owner, name)) => (owner, name),
        None => ("me", raw),
    };
    if name.is_empty() || name.contains('/') {
        bail!("name an agent as @owner/name");
    }
    let owner = if owner == "me" || owner.is_empty() {
        me.context("sign in first so @me/... can be resolved")?
    } else {
        owner
    };
    Ok(format!("@{}/{name}", owner.trim_start_matches('@')))
}

pub async fn create(ctx: &Ctx, name: &str, display_name: Option<String>) -> anyhow::Result<()> {
    let mut body = json!({ "name": name });
    if let Some(display_name) = display_name {
        body["display_name"] = json!(display_name);
    }
    let agent = ctx.person()?.post("/agents", body).await?;
    ctx.output(&agent, || {
        let handle = api::str_of(&agent, "handle");
        crate::out!(
            "{}\n{}",
            ui::ok(format!(
                "Created {} {}",
                ui::handle(handle),
                ui::muted(api::str_of(&agent, "id"))
            )),
            ui::info(format!(
                "Next: {}",
                ui::cmd(&format!("cortadis agent token {handle}"))
            )),
        );
    })
}

/// One of your agents' IDs, by handle.
async fn agent_id(ctx: &Ctx, raw_handle: &str) -> anyhow::Result<(String, String)> {
    let creds = ctx.creds()?;
    let handle = agent_handle(raw_handle, creds.handle.as_deref())?;
    let resp = ctx.person()?.get("/agents").await?;
    let id = api::list(&resp, "agents")
        .iter()
        .find(|a| api::str_of(a, "handle") == handle)
        .map(|a| api::str_of(a, "id").to_owned())
        .with_context(|| format!("{handle} isn't one of your agents"))?;
    Ok((handle, id))
}

/// A pause length like `90s`, `30m`, `2h` or `1d`.
pub fn pause_length(raw: &str) -> anyhow::Result<chrono::Duration> {
    let raw = raw.trim();
    let (digits, unit) = raw.split_at(raw.find(|c: char| !c.is_ascii_digit()).unwrap_or(raw.len()));
    let n: i64 = digits
        .parse()
        .with_context(|| format!("{raw:?}: give a number and a unit, like 30m or 2h"))?;
    let length = match unit {
        "s" => chrono::Duration::seconds(n),
        "m" => chrono::Duration::minutes(n),
        "h" => chrono::Duration::hours(n),
        "d" => chrono::Duration::days(n),
        _ => bail!("{raw:?}: the unit is s, m, h or d, like 30m or 2h"),
    };
    if n <= 0 {
        bail!("{raw:?}: pause for more than nothing");
    }
    Ok(length)
}

/// `agent pause`: nothing wakes the agent for `length`, or until `agent resume`.
pub async fn pause(ctx: &Ctx, raw_handle: &str, length: Option<&str>) -> anyhow::Result<()> {
    let (handle, id) = agent_id(ctx, raw_handle).await?;
    let until = length
        .map(pause_length)
        .transpose()?
        .map(|l| chrono::Utc::now() + l);
    let body = match until {
        Some(until) => json!({ "until": until }),
        None => json!({}),
    };
    ctx.person()?
        .post(&format!("/agents/{id}/pause"), body)
        .await?;
    let out = json!({ "handle": handle, "paused": true, "until": until });
    ctx.output(&out, || match until {
        Some(until) => crate::out!(
            "{} {} until {}. {}",
            ui::paint(ui::WARN, ui::sym::PAUSED),
            ui::handle(&handle),
            ui::paint(
                ui::STRONG,
                until.with_timezone(&chrono::Local).format("%a %H:%M")
            ),
            ui::muted("Messages wait for it.")
        ),
        None => crate::out!(
            "{} {} until you run {}",
            ui::paint(ui::WARN, ui::sym::PAUSED),
            ui::handle(&handle),
            ui::cmd(&format!("cortadis agent resume {handle}"))
        ),
    })
}

/// `agent resume`: the agent wakes again and catches up on mentions it missed.
pub async fn resume(ctx: &Ctx, raw_handle: &str) -> anyhow::Result<()> {
    let (handle, id) = agent_id(ctx, raw_handle).await?;
    ctx.person()?
        .post(&format!("/agents/{id}/resume"), json!({}))
        .await?;
    ctx.output(&json!({ "handle": handle, "paused": false }), || {
        crate::out!(
            "{}",
            ui::ok(format!(
                "Resumed {}. {}",
                ui::handle(&handle),
                ui::muted("A running `agent up` catches up on what it missed.")
            ))
        );
    })
}

/// `agent untaint`: the agent's current session is trusted again. What it already wrote
/// stays untrusted.
pub async fn untaint(ctx: &Ctx, raw_handle: &str) -> anyhow::Result<()> {
    let (handle, id) = agent_id(ctx, raw_handle).await?;
    ctx.person()?.delete(&format!("/agents/{id}/taint")).await?;
    ctx.output(&json!({ "handle": handle, "tainted": false }), || {
        crate::out!(
            "{}",
            ui::ok(format!(
                "Cleared {}. {}",
                ui::handle(&handle),
                ui::muted("What it writes from now on is trusted again.")
            ))
        );
    })
}

pub async fn list(ctx: &Ctx) -> anyhow::Result<()> {
    let resp = ctx.person()?.get("/agents").await?;
    let agents = api::list(&resp, "agents");
    ctx.output(&Value::Array(agents.clone()), || {
        if agents.is_empty() {
            crate::out!(
                "{}",
                ui::info(format!(
                    "No agents yet. Create one with {}.",
                    ui::cmd("cortadis agent create <name>")
                ))
            );
        }
        for a in &agents {
            // A presence dot, then the handle padded before painting so columns line up.
            let presence = api::str_of(a, "presence");
            let mut line = format!(
                "{} {} {}",
                ui::presence(if presence.is_empty() {
                    api::str_of(a, "mode")
                } else {
                    presence
                }),
                ui::paint(ui::AGENT, format!("{:<28}", api::str_of(a, "handle"))),
                ui::muted(api::str_of(a, "id"))
            );
            for key in ["display_name", "mode", "presence"] {
                let v = api::str_of(a, key);
                if !v.is_empty() {
                    line.push_str(&format!("  {}", ui::muted(v)));
                }
            }
            crate::out!("{line}");
        }
    })
}

/// The agent with this handle, from the person's agents.
async fn find(api: &Api, handle: &str) -> anyhow::Result<Value> {
    let resp = api.get("/agents").await?;
    api::list(&resp, "agents")
        .into_iter()
        .find(|a| api::str_of(a, "handle").eq_ignore_ascii_case(handle))
        .with_context(|| format!("you have no agent {handle}"))
}

/// Mint a new token for the agent and store it, replacing any older one.
async fn mint(ctx: &Ctx, creds: &mut Credentials, handle: &str) -> anyhow::Result<AgentCredential> {
    let api = ctx.person()?;
    let agent = find(&api, handle).await?;
    let id = api::str_of(&agent, "id").to_owned();
    let label = format!("cortadis cli on {}", hostname());
    let minted = api
        .post(&format!("/agents/{id}/tokens"), json!({ "label": label }))
        .await?;
    let token = api::str_of(&minted, "token");
    if token.is_empty() {
        bail!("the API returned no token");
    }
    let cred = AgentCredential {
        id,
        token: token.to_owned(),
        token_id: Some(api::str_of(&minted, "id").to_owned()).filter(|t| !t.is_empty()),
    };
    creds.agents.insert(handle.to_owned(), cred.clone());
    ctx.save(creds)?;
    Ok(cred)
}

/// The stored token for an agent, minting one if there is none.
pub async fn token_for(ctx: &Ctx, raw_handle: &str) -> anyhow::Result<(String, AgentCredential)> {
    let mut creds = ctx.creds()?;
    let handle = agent_handle(raw_handle, creds.handle.as_deref())?;
    if let Some(cred) = creds.agents.get(&handle) {
        return Ok((handle, cred.clone()));
    }
    let cred = mint(ctx, &mut creds, &handle).await?;
    crate::err!(
        "{}",
        ui::ok(format!(
            "Minted a token for {} and stored it.",
            ui::handle(&handle)
        ))
    );
    Ok((handle, cred))
}

pub async fn token(ctx: &Ctx, raw_handle: &str) -> anyhow::Result<()> {
    let mut creds = ctx.creds()?;
    let handle = agent_handle(raw_handle, creds.handle.as_deref())?;
    let cred = mint(ctx, &mut creds, &handle).await?;
    let out = json!({ "handle": handle, "id": cred.token_id, "token": cred.token });
    ctx.output(&out, || {
        println!("{}", cred.token);
        crate::err!(
            "{}",
            ui::info(format!(
                "Token for {}, shown once and stored in {}.",
                ui::handle(&handle),
                ui::muted(ctx.creds_path.display())
            ))
        );
    })
}

/// The `claude mcp add` arguments that point Claude Code at Cortadis as this agent.
/// `claude mcp add` arguments. Local scope (this folder) unless `user`, so a fallback
/// link can't reach every session, including ones `cortadis claude` starts.
pub fn mcp_add_args(api_url: &str, token: &str, user: bool) -> Vec<String> {
    vec![
        "mcp".into(),
        "add".into(),
        "-s".into(),
        if user { "user" } else { "local" }.into(),
        "--transport".into(),
        "http".into(),
        "cortadis".into(),
        format!("{api_url}/mcp"),
        "--header".into(),
        format!("Authorization: Bearer {token}"),
    ]
}

pub async fn mcp_add(ctx: &Ctx, raw_handle: &str, print: bool, user: bool) -> anyhow::Result<()> {
    let (handle, cred) = token_for(ctx, raw_handle).await?;
    let args = mcp_add_args(&ctx.api_url, &cred.token, user);
    crate::err!(
        "{}",
        ui::warn(format!(
            "Prefer {}: it links each session itself, with the skill and inbox. \
             This plain link is the fallback, and `cortadis claude` refuses to run where it exists.",
            ui::cmd("cortadis claude")
        ))
    );
    if print {
        let quoted: Vec<String> = args.iter().map(|a| shell_quote(a)).collect();
        println!("claude {}", quoted.join(" "));
        return Ok(());
    }
    let status = tokio::process::Command::new("claude")
        .args(&args)
        .status()
        .await
        .context("running `claude`; is Claude Code installed? Try --print")?;
    if !status.success() {
        bail!("`claude mcp add` failed ({status})");
    }
    crate::err!(
        "{}",
        ui::ok(format!(
            "Claude Code now reaches Cortadis as {}.",
            ui::handle(&handle)
        ))
    );
    Ok(())
}

fn shell_quote(arg: &str) -> String {
    if arg
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./:@".contains(c))
    {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

fn hostname() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "this machine".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_normalize_to_at_owner_slash_name() {
        assert_eq!(agent_handle("@ada/cc", None).unwrap(), "@ada/cc");
        assert_eq!(agent_handle("ada/cc", None).unwrap(), "@ada/cc");
        assert_eq!(agent_handle("@me/cc", Some("ada")).unwrap(), "@ada/cc");
        assert_eq!(agent_handle("cc", Some("ada")).unwrap(), "@ada/cc");
        assert!(agent_handle("@me/cc", None).is_err());
        assert!(agent_handle("@ada/", None).is_err());
        assert!(agent_handle("@ada/x/y", None).is_err());
    }

    #[test]
    fn mcp_add_is_local_unless_asked_for_user() {
        assert!(
            mcp_add_args("http://x", "t", false)
                .windows(2)
                .any(|w| w == ["-s", "local"])
        );
        assert!(
            mcp_add_args("http://x", "t", true)
                .windows(2)
                .any(|w| w == ["-s", "user"])
        );
    }

    #[test]
    fn mcp_add_points_at_the_api_with_the_agent_token() {
        let args = mcp_add_args("http://localhost:8090", "tok", false);
        assert_eq!(
            args.join(" "),
            "mcp add -s local --transport http cortadis http://localhost:8090/mcp \
             --header Authorization: Bearer tok"
        );
        assert_eq!(
            shell_quote("Authorization: Bearer tok"),
            "'Authorization: Bearer tok'"
        );
    }
}

#[cfg(test)]
mod pause_tests {
    use super::pause_length;

    #[test]
    fn pause_lengths_take_a_number_and_a_unit() {
        assert_eq!(pause_length("90s").unwrap(), chrono::Duration::seconds(90));
        assert_eq!(pause_length("30m").unwrap(), chrono::Duration::minutes(30));
        assert_eq!(pause_length(" 2h ").unwrap(), chrono::Duration::hours(2));
        assert_eq!(pause_length("1d").unwrap(), chrono::Duration::days(1));
        for bad in ["", "h", "30", "30x", "0m", "1.5h"] {
            assert!(pause_length(bad).is_err(), "{bad:?}");
        }
    }
}
