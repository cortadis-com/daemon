//! Harness permission modes. The spec's `permissions` picks one of the modes
//! a harness offers when its session opens, so the decision queue sees every
//! tool call the harness gates, whatever the machine's local harness
//! settings say (Claude Code's shim otherwise starts in the user's
//! `defaultMode`, often `auto`, and never sends `session/request_permission`).
//!
//! A harness offers modes as a `mode` config option (ACP session config
//! options, preferred) or as session modes (`session/set_mode`). Mode ids by
//! shim, from their sources:
//!
//! - `claude-agent-acp`: `default` (asks before changes), `acceptEdits`,
//!   `plan`, `auto` (Claude's own reviewer decides), `bypassPermissions`
//!   (when not disabled by policy), `dontAsk`.
//! - `codex-acp`: `read-only` (approval for edits and network),
//!   `workspace-write` (edits in the workspace run), `agent` (Codex's auto
//!   reviewer, its default), `agent-full-access` (approval `never`).

//!
//! pi's adapters offer thinking levels as modes, not permission modes, so
//! none of these match. `pi-acpinator` takes its approval level from
//! `PI_ACPINATOR_APPROVAL` instead (see [`harness_env`]); `pi-acp` has no
//! approvals at all (pi runs its tools without asking).

use agent_client_protocol_schema::v1 as acp;
use cortadis_daemon_protocol::agent::Permissions;
use serde_json::Value;

/// Mode ids for a permissions level, best first. Built-ins that publish a
/// mapping use it; others (pi, configured commands) try every known id.
pub fn candidates(harness: &str, p: Permissions) -> Vec<&'static str> {
    match crate::harness::builtin(harness) {
        Some(d) if d.modes.any() => d.modes.candidates(p).to_vec(),
        _ => crate::harness::union_candidates(p),
    }
}

/// Environment that sets a harness's permission level when it takes it
/// from the environment rather than as an ACP mode. The spec's own `env`
/// wins.
pub fn harness_env(harness: &str, p: Permissions) -> Vec<(&'static str, &'static str)> {
    match crate::harness::builtin(harness).and_then(|d| d.approval_env.as_ref()) {
        Some(a) => vec![(a.var, a.value(p))],
        None => Vec::new(),
    }
}

/// How a harness offers its modes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Offer {
    /// A select config option in the `mode` category.
    Config {
        id: String,
        current: String,
        values: Vec<String>,
    },
    /// Session modes.
    Modes { current: String, ids: Vec<String> },
}

impl Offer {
    pub fn current(&self) -> &str {
        match self {
            Offer::Config { current, .. } | Offer::Modes { current, .. } => current,
        }
    }

    fn values(&self) -> &[String] {
        match self {
            Offer::Config { values, .. } => values,
            Offer::Modes { ids, .. } => ids,
        }
    }
}

/// The mode config option among `options`, if any.
pub fn mode_option(options: &[acp::SessionConfigOption]) -> Option<Offer> {
    options.iter().find_map(|o| {
        let is_mode = matches!(o.category, Some(acp::SessionConfigOptionCategory::Mode))
            || (o.category.is_none() && o.id.0.as_ref() == "mode");
        let acp::SessionConfigKind::Select(sel) = &o.kind else {
            return None;
        };
        if !is_mode {
            return None;
        }
        let values = match &sel.options {
            acp::SessionConfigSelectOptions::Ungrouped(v) => {
                v.iter().map(|x| x.value.0.to_string()).collect()
            }
            acp::SessionConfigSelectOptions::Grouped(g) => g
                .iter()
                .flat_map(|g| g.options.iter().map(|x| x.value.0.to_string()))
                .collect(),
            _ => Vec::new(),
        };
        Some(Offer::Config {
            id: o.id.0.to_string(),
            current: sel.current_value.0.to_string(),
            values,
        })
    })
}

/// What the harness offers, from a `session/new`, `session/load` or
/// `session/resume` result. Config options win over session modes.
pub fn offered(result: &Value) -> Option<Offer> {
    if let Some(opts) = result.get("configOptions")
        && let Ok(opts) = serde_json::from_value::<Vec<acp::SessionConfigOption>>(opts.clone())
        && let Some(o) = mode_option(&opts)
    {
        return Some(o);
    }
    let modes: acp::SessionModeState = serde_json::from_value(result.get("modes")?.clone()).ok()?;
    Some(Offer::Modes {
        current: modes.current_mode_id.0.to_string(),
        ids: modes
            .available_modes
            .iter()
            .map(|m| m.id.0.to_string())
            .collect(),
    })
}

/// The mode to use for `p`, or None if the harness offers none of ours.
pub fn pick(harness: &str, offer: &Offer, p: Permissions) -> Option<String> {
    candidates(harness, p)
        .iter()
        .find(|c| offer.values().iter().any(|v| v == **c))
        .map(|c| c.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn claude_modes(current: &str) -> Value {
        json!({"sessionId": "s", "modes": {"currentModeId": current, "availableModes": [
            {"id": "default", "name": "Manual"},
            {"id": "acceptEdits", "name": "Accept edits"},
            {"id": "plan", "name": "Plan"},
            {"id": "auto", "name": "Auto"},
            {"id": "bypassPermissions", "name": "Bypass permissions"},
        ]}})
    }

    #[test]
    fn claude_session_modes() {
        let o = offered(&claude_modes("auto")).unwrap();
        assert_eq!(o.current(), "auto");
        assert!(matches!(o, Offer::Modes { .. }));
        assert_eq!(
            pick("claude-code", &o, Permissions::Ask).as_deref(),
            Some("default")
        );
        assert_eq!(
            pick("claude-code", &o, Permissions::AutoEdits).as_deref(),
            Some("acceptEdits")
        );
        assert_eq!(
            pick("claude-code", &o, Permissions::Auto).as_deref(),
            Some("bypassPermissions")
        );
    }

    #[test]
    fn config_option_wins_and_codex_ids() {
        let v = json!({
            "sessionId": "s",
            "modes": {"currentModeId": "x", "availableModes": [{"id": "x", "name": "X"}]},
            "configOptions": [
                {"id": "model", "name": "Model", "category": "model", "type": "select",
                 "currentValue": "m", "options": [{"value": "m", "name": "M"}]},
                {"id": "mode", "name": "Mode", "category": "mode", "type": "select",
                 "currentValue": "agent", "options": [
                    {"value": "read-only", "name": "Read-only"},
                    {"value": "workspace-write", "name": "Workspace"},
                    {"value": "agent", "name": "Auto review"},
                    {"value": "agent-full-access", "name": "Full access"},
                 ]},
            ],
        });
        let o = offered(&v).unwrap();
        assert_eq!(
            o,
            Offer::Config {
                id: "mode".into(),
                current: "agent".into(),
                values: vec![
                    "read-only".into(),
                    "workspace-write".into(),
                    "agent".into(),
                    "agent-full-access".into()
                ],
            }
        );
        assert_eq!(
            pick("codex", &o, Permissions::Ask).as_deref(),
            Some("read-only")
        );
        assert_eq!(
            pick("codex", &o, Permissions::AutoEdits).as_deref(),
            Some("workspace-write")
        );
        assert_eq!(
            pick("codex", &o, Permissions::Auto).as_deref(),
            Some("agent-full-access")
        );
    }

    #[test]
    fn auto_falls_back_to_the_harness_reviewer() {
        let v = json!({"modes": {"currentModeId": "default", "availableModes": [
            {"id": "default", "name": "Manual"}, {"id": "auto", "name": "Auto"}]}});
        let o = offered(&v).unwrap();
        assert_eq!(
            pick("claude-code", &o, Permissions::Auto).as_deref(),
            Some("auto")
        );
    }

    #[test]
    fn nothing_offered() {
        assert_eq!(offered(&json!({"sessionId": "s"})), None);
        let v =
            json!({"modes": {"currentModeId": "a", "availableModes": [{"id": "a", "name": "A"}]}});
        assert_eq!(
            pick("claude-code", &offered(&v).unwrap(), Permissions::Ask),
            None
        );
    }
}
