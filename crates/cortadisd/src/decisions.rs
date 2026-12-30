//! The decision queue (#15): an agent's session stops and asks its owner.
//!
//! A session waits on each decision until the first answer, a cancel, or the
//! deadline from the agent's `decisions` policy. One answer wins wherever it
//! comes from; later ones get CONFLICT "already decided by X via Y". Every
//! decision and its answer go to the agent's session log and out as
//! DecisionRequested / DecisionResolved events. Each deadline is one timer,
//! aborted when the decision is answered, so nothing wakes while idle.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use cortadis_daemon_protocol::agent::{DecisionPolicy, OnTimeout};
use cortadis_daemon_protocol::decision::{
    Decision, DecisionAnswer, DecisionAnswerParams, DecisionKind, plan,
};
use cortadis_daemon_protocol::events::{Event, OutputStream};
use cortadis_daemon_protocol::rpc::{RpcError, codes};
use tokio::sync::oneshot;

use crate::agents::{now_unix, session_log};
use crate::daemon::Daemon;

/// Answers kept to explain late answers.
const KEEP_DECIDED: usize = 512;

#[derive(Default)]
pub struct Decisions {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    pending: BTreeMap<String, Pending>,
    decided: VecDeque<(String, DecisionAnswer)>,
}

struct Pending {
    decision: Decision,
    /// The option a deny (timeout, policy) picks; None means "cancelled".
    deny: Option<String>,
    tx: oneshot::Sender<DecisionAnswer>,
    timer: Option<tokio::task::AbortHandle>,
}

impl Decisions {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waiting decisions, oldest first, optionally for one agent.
    pub fn list(&self, agent: Option<&str>) -> Vec<Decision> {
        let mut v: Vec<Decision> = self
            .lock()
            .pending
            .values()
            .filter(|p| agent.is_none_or(|a| p.decision.agent == a))
            .map(|p| p.decision.clone())
            .collect();
        v.sort_by_key(|d| (d.asked_at, d.id.clone()));
        v
    }
}

/// Queue a decision. `decision.id`, `asked_at` and `deadline` are filled in.
/// The receiver gets the answer that wins.
pub fn ask(
    d: &Arc<Daemon>,
    mut decision: Decision,
    deny: Option<String>,
    policy: &DecisionPolicy,
) -> (String, oneshot::Receiver<DecisionAnswer>) {
    let id = format!("dec-{}", d.next_id());
    let now = now_unix();
    decision.id = id.clone();
    decision.asked_at = now;
    decision.deadline = (policy.timeout_secs > 0).then(|| now + policy.timeout_secs);
    let (tx, rx) = oneshot::channel();
    let timer = (policy.timeout_secs > 0).then(|| {
        let d = d.clone();
        let id = id.clone();
        let secs = policy.timeout_secs;
        let on_timeout = policy.on_timeout;
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
            timed_out(&d, &id, on_timeout);
        })
        .abort_handle()
    });
    let opts: Vec<&str> = decision.options.iter().map(|o| o.id.as_str()).collect();
    session_log(
        d,
        &decision.agent,
        decision.session,
        OutputStream::Daemon,
        &format!(
            "? decision {id} ({}): {} [{}]",
            kind_word(&decision),
            decision.prompt,
            opts.join(", ")
        ),
    );
    log::info!("agent {}: decision {id} waiting", decision.agent);
    d.decisions.lock().pending.insert(
        id.clone(),
        Pending {
            decision: decision.clone(),
            deny,
            tx,
            timer,
        },
    );
    d.emit(Event::DecisionRequested { decision });
    (id, rx)
}

fn kind_word(d: &Decision) -> String {
    serde_json::to_value(d.kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// `decision.answer`.
pub fn answer(d: &Arc<Daemon>, p: DecisionAnswerParams) -> Result<DecisionAnswer, RpcError> {
    {
        let g = d.decisions.lock();
        match g.pending.get(&p.id) {
            Some(pd) => {
                let dec = &pd.decision;
                match (&p.option, &p.text) {
                    (Some(o), _) if !dec.options.iter().any(|x| &x.id == o) => {
                        let ids: Vec<&str> = dec.options.iter().map(|x| x.id.as_str()).collect();
                        return Err(RpcError::new(
                            codes::INVALID_PARAMS,
                            format!("{} has no option {o:?}; options: {}", p.id, ids.join(", ")),
                        ));
                    }
                    (None, Some(_)) if !dec.allow_text => {
                        return Err(RpcError::new(
                            codes::INVALID_PARAMS,
                            format!("{} takes an option, not free text", p.id),
                        ));
                    }
                    (None, None) => {
                        return Err(RpcError::new(
                            codes::INVALID_PARAMS,
                            "give an option or text",
                        ));
                    }
                    (None, Some(t)) if t.trim().is_empty() => {
                        return Err(RpcError::new(
                            codes::INVALID_PARAMS,
                            "the text is empty; give an option or text",
                        ));
                    }
                    (Some(o), t)
                        if dec.kind == DecisionKind::Plan
                            && o == plan::CHANGES
                            && t.as_deref().is_none_or(|t| t.trim().is_empty()) =>
                    {
                        return Err(RpcError::new(
                            codes::INVALID_PARAMS,
                            format!("{}: {o} needs text saying what to change", p.id),
                        ));
                    }
                    _ => {}
                }
            }
            None => return Err(already_or_missing(&g, &p.id)),
        }
    }
    resolve(
        d,
        &p.id,
        DecisionAnswer {
            option: p.option,
            text: p.text,
            by: "owner".into(),
            via: p.via,
            at: now_unix(),
        },
    )
}

fn already_or_missing(g: &Inner, id: &str) -> RpcError {
    match g.decided.iter().find(|(i, _)| i == id) {
        Some((_, a)) => RpcError::new(
            codes::CONFLICT,
            format!("{id} was already decided by {} via {}", a.by, a.via),
        )
        .with_data(serde_json::to_value(a).unwrap_or_default()),
        None => RpcError::new(codes::NOT_FOUND, format!("no decision {id:?} is waiting")),
    }
}

/// Settle a decision once. Errors if it is not waiting.
pub fn resolve(
    d: &Arc<Daemon>,
    id: &str,
    answer: DecisionAnswer,
) -> Result<DecisionAnswer, RpcError> {
    let pd = {
        let mut g = d.decisions.lock();
        let Some(pd) = g.pending.remove(id) else {
            return Err(already_or_missing(&g, id));
        };
        g.decided.push_back((id.to_string(), answer.clone()));
        while g.decided.len() > KEEP_DECIDED {
            g.decided.pop_front();
        }
        pd
    };
    if let Some(t) = &pd.timer {
        t.abort();
    }
    let what = answer
        .option
        .clone()
        .or_else(|| answer.text.as_ref().map(|t| format!("{t:?}")))
        .unwrap_or_else(|| "cancelled".into());
    session_log(
        d,
        &pd.decision.agent,
        pd.decision.session,
        OutputStream::Daemon,
        &format!("decision {id}: {what} by {} via {}", answer.by, answer.via),
    );
    let _ = pd.tx.send(answer.clone());
    d.emit(Event::DecisionResolved {
        id: id.to_string(),
        agent: pd.decision.agent.clone(),
        answer: answer.clone(),
    });
    Ok(answer)
}

fn timed_out(d: &Arc<Daemon>, id: &str, on_timeout: OnTimeout) {
    let option = {
        let g = d.decisions.lock();
        let Some(pd) = g.pending.get(id) else { return };
        match on_timeout {
            OnTimeout::Recommended => pd.decision.recommended.clone().or(pd.deny.clone()),
            OnTimeout::Deny => pd.deny.clone(),
        }
    };
    let _ = resolve(
        d,
        id,
        DecisionAnswer {
            option,
            text: None,
            by: "timeout".into(),
            via: "daemon".into(),
            at: now_unix(),
        },
    );
}

/// The harness withdrew the request behind decision `id`.
pub fn withdraw(d: &Arc<Daemon>, id: &str) {
    let _ = resolve(
        d,
        id,
        DecisionAnswer {
            option: None,
            text: None,
            by: "harness".into(),
            via: "daemon".into(),
            at: now_unix(),
        },
    );
}

/// Resolve every waiting decision of a session as cancelled (turn cancelled,
/// session ended). `by` says why.
pub fn cancel_session(d: &Arc<Daemon>, agent: &str, session: u64, by: &str) {
    let ids: Vec<String> = d
        .decisions
        .lock()
        .pending
        .values()
        .filter(|p| p.decision.agent == agent && p.decision.session == Some(session))
        .map(|p| p.decision.id.clone())
        .collect();
    for id in ids {
        let _ = resolve(
            d,
            &id,
            DecisionAnswer {
                option: None,
                text: None,
                by: by.into(),
                via: "daemon".into(),
                at: now_unix(),
            },
        );
    }
}
