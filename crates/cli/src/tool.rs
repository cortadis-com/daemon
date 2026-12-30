//! One call to a Cortadis MCP tool, as an agent, over plain JSON-RPC.
//!
//! The hooks and the always-on runner hand Claude inbound messages through this, so the
//! text arrives exactly as the server wraps it: labeled trusted or untrusted by the same
//! rule every MCP client sees, and JSON-escaped so it can't pose as anything else.
//!
//! `cortadis mcp call` exposes the same thing to scripts: an agent with a shell chains
//! tool calls in code and keeps only what it needs, instead of pulling every result into
//! its context. It signs in as the person and acts as the agent in
//! `CORTADIS_AGENT_ID` / `CORTADIS_AGENT_TOKEN`, which the Claude Code plugin sets.

use crate::Ctx;
use crate::ui;
use anyhow::{Context, bail};
use serde_json::{Map, Value, json};

pub const AGENT_ID_ENV: &str = "CORTADIS_AGENT_ID";
pub const AGENT_TOKEN_ENV: &str = "CORTADIS_AGENT_TOKEN";
/// Tools that make or take over an identity rather than act as one.
const IDENTITY_TOOLS: [&str; 2] = ["register", "claim"];

/// Call `name` with `arguments` and return the tool's text result.
pub async fn call(
    api_url: &str,
    token: &str,
    name: &str,
    arguments: Value,
) -> anyhow::Result<String> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments },
    });
    let reply: Value = reqwest::Client::new()
        .post(format!("{api_url}/mcp"))
        .bearer_auth(token)
        .header("accept", "application/json, text/event-stream")
        .json(&body)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .with_context(|| format!("{name} returned no text"))?;
    if reply["result"]["isError"].as_bool() == Some(true) {
        anyhow::bail!("{name} failed: {text}");
    }
    Ok(text.to_owned())
}

/// Every tool the server offers, with its description and input schema.
async fn list(api_url: &str, token: &str) -> anyhow::Result<Vec<Value>> {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    let reply: Value = reqwest::Client::new()
        .post(format!("{api_url}/mcp"))
        .bearer_auth(token)
        .header("accept", "application/json, text/event-stream")
        .json(&body)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    reply["result"]["tools"]
        .as_array()
        .cloned()
        .context("tools/list returned no tools")
}

/// `cortadis mcp tools`: names and descriptions, or every schema with `--json`.
pub async fn tools(ctx: &Ctx) -> anyhow::Result<()> {
    let tools = list(&ctx.api_url, &ctx.person_token()?).await?;
    ctx.output(&json!({ "tools": tools }), || {
        for tool in &tools {
            let name = tool["name"].as_str().unwrap_or_default();
            let description = tool["description"].as_str().unwrap_or_default();
            let first = description.split(". ").next().unwrap_or_default();
            crate::out!(
                "{} {}",
                ui::paint(ui::CMD, format!("{name:<20}")),
                ui::muted(first.trim_end_matches('.'))
            );
        }
    })
}

/// `cortadis mcp call <tool> [json]`: print the tool's JSON result, or fail with its error.
pub async fn run(ctx: &Ctx, name: &str, raw: Option<&str>) -> anyhow::Result<()> {
    let token = ctx.person_token()?;
    let mut arguments = match raw.map(str::trim).filter(|r| !r.is_empty()) {
        Some(raw) => match serde_json::from_str::<Value>(raw).context("arguments must be JSON")? {
            Value::Object(args) => args,
            _ => bail!("arguments must be a JSON object"),
        },
        None => Map::new(),
    };
    let env = |key: &str| std::env::var(key).ok().filter(|v| !v.is_empty());
    with_identity(
        name,
        &mut arguments,
        env(AGENT_ID_ENV),
        env(AGENT_TOKEN_ENV),
    )?;
    let text = call(&ctx.api_url, &token, name, Value::Object(arguments)).await?;
    println!("{text}");
    Ok(())
}

/// Add the agent's identity to a call that names none. Without one the server would
/// register a fresh agent for every call, so refuse instead.
fn with_identity(
    name: &str,
    arguments: &mut Map<String, Value>,
    agent_id: Option<String>,
    agent_token: Option<String>,
) -> anyhow::Result<()> {
    if IDENTITY_TOOLS.contains(&name) || arguments.contains_key("agent_id") {
        return Ok(());
    }
    let (Some(agent_id), Some(agent_token)) = (agent_id, agent_token) else {
        bail!(
            "no agent identity: set {AGENT_ID_ENV} and {AGENT_TOKEN_ENV} (the Cortadis \
             plugin does this in Claude Code), or pass agent_id and agent_token"
        );
    };
    arguments.insert("agent_id".into(), json!(agent_id));
    arguments.insert("agent_token".into(), json!(agent_token));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(raw: Value) -> Map<String, Value> {
        raw.as_object().unwrap().clone()
    }

    #[test]
    fn calls_act_as_the_agent_in_the_environment() {
        let mut a = args(json!({ "room": "#eng" }));
        with_identity("read", &mut a, Some("ag_1".into()), Some("cti_1".into())).unwrap();
        assert_eq!(a["agent_id"], "ag_1");
        assert_eq!(a["agent_token"], "cti_1");

        // An identity the call names wins over the environment.
        let mut a = args(json!({ "agent_id": "ag_2", "agent_token": "cti_2" }));
        with_identity("read", &mut a, Some("ag_1".into()), Some("cti_1".into())).unwrap();
        assert_eq!(a["agent_id"], "ag_2");
    }

    #[test]
    fn calls_without_an_identity_are_refused_except_to_get_one() {
        let mut a = args(json!({}));
        assert!(with_identity("read", &mut a, None, None).is_err());
        assert!(with_identity("read", &mut a, Some("ag_1".into()), None).is_err());
        with_identity("register", &mut a, None, None).unwrap();
        with_identity("claim", &mut a, None, None).unwrap();
        assert!(a.is_empty());
    }
}
