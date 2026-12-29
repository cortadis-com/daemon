//! Trust policy: who a prompt comes from decides what happens to it.
//!
//! Every prompt with an origin goes through [`prompt`]: the owner's own
//! prompts (and prompts with no origin) follow `trust.owner`, org members
//! `trust.org`, everyone else `trust.outside`. `process` delivers the prompt,
//! `approval` first puts a trust decision in the decision queue and
//! delivers only on "allow", `deny` refuses, and `vm` runs the prompt at
//! tier 2: in the agent's running tier 2 session, or in a new session at
//! isolation vm when none runs (refused while a tier 1 session runs).
//! Room delivery (#6) calls [`prompt`] with the sender's origin.

use std::sync::Arc;

use cortadis_daemon_protocol::agent::{AgentInfo, Isolation, Origin, TrustAction, TrustPolicy};
use cortadis_daemon_protocol::decision::{Decision, DecisionContext, DecisionKind, DecisionOption};
use cortadis_daemon_protocol::events::OutputStream;
use cortadis_daemon_protocol::rpc::{RpcError, codes};

use crate::agents::{self, session_log};
use crate::daemon::Daemon;
use crate::decisions;

pub const ALLOW: &str = "allow";
pub const DENY: &str = "deny";

/// The action the policy takes for a request from `origin`.
pub fn action(policy: &TrustPolicy, origin: Origin) -> TrustAction {
    match origin {
        Origin::Owner => policy.owner,
        Origin::Org => policy.org,
        Origin::Outside => policy.outside,
    }
}

/// A prompt from its origin (None: the owner), gated by the agent's policy.
/// With `approval` the prompt waits for the decision and the agent's
/// current state is returned right away.
pub fn prompt(
    d: &Arc<Daemon>,
    name: &str,
    prompt: agents::Prompt,
    queue: bool,
    requested_by: Option<String>,
) -> Result<AgentInfo, RpcError> {
    let info = d.agents.info(name)?;
    let origin = prompt.origin.unwrap_or_default();
    let who = requested_by
        .clone()
        .unwrap_or_else(|| origin.as_str().to_string());
    match action(&info.spec.trust, origin) {
        TrustAction::Process => agents::prompt_with(d, name, prompt, queue),
        TrustAction::Vm => {
            if info.spec.isolation != Isolation::Vm {
                session_log(
                    d,
                    name,
                    None,
                    OutputStream::Daemon,
                    &format!("-- trust: a prompt from {who} ({origin}) runs at isolation vm"),
                );
            }
            agents::prompt_tier2(
                d,
                name,
                prompt,
                queue,
                &format!(
                    "{name}'s trust policy runs requests from {origin} at isolation vm (tier 2)"
                ),
            )
        }
        TrustAction::Deny => {
            session_log(
                d,
                name,
                None,
                OutputStream::Daemon,
                &format!("-- trust: refused a prompt from {who} ({origin})"),
            );
            Err(RpcError::new(
                codes::TRUST_REFUSED,
                format!("{name}'s trust policy refuses requests from {origin}"),
            ))
        }
        TrustAction::Approval => {
            let decision = Decision {
                id: String::new(),
                agent: name.to_string(),
                session: info.session.as_ref().map(|s| s.id),
                kind: DecisionKind::Trust,
                prompt: format!("{who} ({origin}) wants {name} to work on a prompt"),
                options: vec![
                    DecisionOption {
                        id: ALLOW.into(),
                        label: "Allow".into(),
                        description: Some("Deliver the prompt to the agent".into()),
                    },
                    DecisionOption {
                        id: DENY.into(),
                        label: "Deny".into(),
                        description: Some("Drop the prompt".into()),
                    },
                ],
                recommended: None,
                allow_text: false,
                context: DecisionContext {
                    room: prompt.item.as_ref().and_then(|i| i.room.clone()),
                    requested_by,
                    detail: Some(prompt.text.clone()),
                    extra: serde_json::Value::Null,
                },
                asked_at: 0,
                deadline: None,
            };
            let (id, rx) = decisions::ask(d, decision, Some(DENY.into()), &info.spec.decisions);
            let d = d.clone();
            let name = name.to_string();
            tokio::spawn(async move {
                let allowed = matches!(rx.await, Ok(a) if a.option.as_deref() == Some(ALLOW));
                if !allowed {
                    session_log(
                        &d,
                        &name,
                        None,
                        OutputStream::Daemon,
                        &format!("-- trust: prompt from {who} dropped ({id} not allowed)"),
                    );
                    return;
                }
                if let Err(e) = agents::prompt_with(&d, &name, prompt, queue) {
                    session_log(
                        &d,
                        &name,
                        None,
                        OutputStream::Daemon,
                        &format!(
                            "-- trust: prompt from {who} allowed ({id}) but not delivered: {}",
                            e.message
                        ),
                    );
                }
            });
            Ok(info)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping() {
        let p = TrustPolicy::default();
        assert_eq!(action(&p, Origin::Owner), TrustAction::Process);
        assert_eq!(action(&p, Origin::Org), TrustAction::Process);
        assert_eq!(action(&p, Origin::Outside), TrustAction::Approval);
        let p = TrustPolicy {
            owner: TrustAction::Process,
            org: TrustAction::Vm,
            outside: TrustAction::Deny,
        };
        assert_eq!(action(&p, Origin::Owner), TrustAction::Process);
        assert_eq!(action(&p, Origin::Org), TrustAction::Vm);
        assert_eq!(action(&p, Origin::Outside), TrustAction::Deny);
        assert_eq!(Origin::default(), Origin::Owner);
    }
}
