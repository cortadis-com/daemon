#![cfg(unix)]
//! Sessions over ACP against the fake agent (crates/fake-acp-agent): prompt,
//! streaming, permission requests answered, timed out and cancelled,
//! questions and plans answered, timed out and cancelled, cancel, resume,
//! version drift, and harness.list. No model calls.

mod common;

use common::*;
use cortadis_daemon_protocol::agent::*;
use cortadis_daemon_protocol::client::Client;
use cortadis_daemon_protocol::decision::{DecisionAnswerParams, DecisionKind};
use cortadis_daemon_protocol::events::{Event, EventNotification, OutputStream, SubscribeParams};
use cortadis_daemon_protocol::harness::{
    HarnessListParams, HarnessProtocol, HarnessSetParams, VersionSupport,
};
use cortadis_daemon_protocol::methods::*;
use cortadis_daemon_protocol::rpc::codes;

fn spec(d: &TestDaemon, name: &str) -> AgentSpec {
    let mut s = AgentSpec::new(name, "fake", d.project(name));
    s.env
        .insert("FAKE_ACP_STATE".into(), d.project("fake-state"));
    // The fake keeps session histories there, outside the agent's folder.
    s.mounts.push(Mount {
        path: d.project("fake-state"),
        read_only: false,
    });
    s
}

fn subscribe(d: &TestDaemon, agent: &str) -> Client {
    let mut ev = d.client();
    ev.call::<Subscribe>(&SubscribeParams {
        topics: vec![],
        agent: Some(agent.into()),
    })
    .unwrap();
    ev
}

/// The next event matching `f`.
fn wait_event<T>(ev: &mut Client, mut f: impl FnMut(&Event) -> Option<T>) -> T {
    loop {
        let n = ev.next_notification().expect("event");
        let e: EventNotification = serde_json::from_value(n.params).unwrap();
        if std::env::var_os("ACP_TEST_TRACE").is_some() {
            eprintln!("EV {:?}", e.event);
        }
        if let Some(v) = f(&e.event) {
            return v;
        }
    }
}

/// The next complete line on `stream` containing `needle`.
fn output(ev: &mut Client, stream: OutputStream, needle: &str) -> String {
    wait_event(ev, |e| match e {
        Event::SessionOutput {
            stream: s,
            line,
            partial: false,
            ..
        } if *s == stream && line.contains(needle) => Some(line.clone()),
        _ => None,
    })
}

/// Streamed text that has not ended a line yet.
fn partial(ev: &mut Client, stream: OutputStream, needle: &str) {
    wait_event(ev, |e| match e {
        Event::SessionOutput {
            stream: s,
            line,
            partial: true,
            ..
        } if *s == stream && line.contains(needle) => Some(()),
        _ => None,
    })
}

fn turn_ended(ev: &mut Client) -> (String, Option<cortadis_daemon_protocol::harness::Usage>) {
    wait_event(ev, |e| match e {
        Event::SessionTurnEnded {
            stop_reason, usage, ..
        } => Some((stop_reason.clone(), usage.clone())),
        _ => None,
    })
}

fn run_with(c: &mut Client, name: &str, prompt: Option<&str>, fresh: bool) -> AgentInfo {
    c.call::<AgentRun>(&RunParams {
        name: name.into(),
        prompt: prompt.map(Into::into),
        fresh,
        ..Default::default()
    })
    .unwrap()
}

fn prompt(c: &mut Client, name: &str, text: &str) {
    c.call::<AgentPrompt>(&PromptParams {
        name: name.into(),
        text: text.into(),
        ..Default::default()
    })
    .unwrap();
}

fn get(c: &mut Client, name: &str) -> AgentInfo {
    c.call::<AgentGet>(&NameParams { name: name.into() })
        .unwrap()
}

fn answer(
    c: &mut Client,
    id: &str,
    option: &str,
) -> Result<
    cortadis_daemon_protocol::decision::DecisionAnswer,
    cortadis_daemon_protocol::client::ClientError,
> {
    c.call::<DecisionAnswer>(&DecisionAnswerParams {
        id: id.into(),
        option: Some(option.into()),
        text: None,
        via: "cli".into(),
    })
}

#[test]
fn prompt_streams_steps_and_usage() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "a"),
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "a", Some("hello"), false);

    output(&mut ev, OutputStream::Thought, "thinking about hello");
    // Live pieces first, then the whole line.
    partial(&mut ev, OutputStream::Agent, "ec");
    // Two chunks joined into one line.
    assert_eq!(output(&mut ev, OutputStream::Agent, "echo"), "echo: hello");
    output(
        &mut ev,
        OutputStream::Usage,
        "context 1000/200000, cost 0.0100 USD",
    );
    let (stop, usage) = turn_ended(&mut ev);
    assert_eq!(stop, "end_turn");
    let usage = usage.unwrap();
    assert_eq!(usage.turns, 1);
    assert_eq!(usage.context_used, Some(1000));
    assert_eq!(usage.currency.as_deref(), Some("USD"));

    prompt(&mut c, "a", "tool");
    output(
        &mut ev,
        OutputStream::Tool,
        "Read README.md [read] in_progress",
    );
    output(&mut ev, OutputStream::Tool, "t1 completed");
    turn_ended(&mut ev);
    prompt(&mut c, "a", "plan");
    output(&mut ev, OutputStream::Plan, "[x] look around");
    output(&mut ev, OutputStream::Plan, "[ ] fix it");
    turn_ended(&mut ev);

    let s = get(&mut c, "a").session.unwrap();
    assert_eq!(
        s.harness_version.as_deref(),
        Some("cortadis-fake-agent 1.0.0")
    );
    assert!(s.harness_session.unwrap().starts_with("fake-"));
    assert!(!s.resumed);
    assert!(s.capabilities.unwrap().load_session);
    assert!(!s.busy);
    assert_eq!(s.usage.unwrap().turns, 3);
}

#[test]
fn prompts_queue_behind_a_running_turn() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "a"),
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "a", Some("slow"), false);
    partial(&mut ev, OutputStream::Agent, "working");
    prompt(&mut c, "a", "after");
    let s = get(&mut c, "a").session.unwrap();
    assert!(s.busy);
    assert_eq!(s.queued_prompts, 1);
    c.call::<AgentCancel>(&NameParams { name: "a".into() })
        .unwrap();
    assert_eq!(turn_ended(&mut ev).0, "cancelled");
    output(&mut ev, OutputStream::Agent, "echo: after");
    assert_eq!(turn_ended(&mut ev).0, "end_turn");
}

#[test]
fn permission_answered_once() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "a"),
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "a", Some("permission"), false);

    let dec = wait_event(&mut ev, |e| match e {
        Event::DecisionRequested { decision } => Some(decision.clone()),
        _ => None,
    });
    assert_eq!(dec.kind, DecisionKind::Permission);
    assert_eq!(dec.agent, "a");
    assert_eq!(dec.prompt, "Allow rm -rf build?");
    assert_eq!(dec.context.detail.as_deref(), Some("rm -rf build"));
    let ids: Vec<&str> = dec.options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, ["allow", "allow-always", "reject"]);
    assert_eq!(dec.options[0].description.as_deref(), Some("allow_once"));
    assert_eq!(dec.recommended, None);
    assert!(dec.deadline.is_some());

    let list = c.call::<DecisionList>(&Default::default()).unwrap();
    assert_eq!(list, vec![dec.clone()]);
    assert_eq!(
        answer(&mut c, &dec.id, "maybe").unwrap_err().code(),
        Some(codes::INVALID_PARAMS)
    );

    let a = answer(&mut c, &dec.id, "allow").unwrap();
    assert_eq!((a.by.as_str(), a.via.as_str()), ("owner", "cli"));
    let resolved = wait_event(&mut ev, |e| match e {
        Event::DecisionResolved { id, answer, .. } => Some((id.clone(), answer.clone())),
        _ => None,
    });
    assert_eq!(resolved.0, dec.id);
    output(&mut ev, OutputStream::Tool, "t2 completed");
    output(&mut ev, OutputStream::Agent, "permission: allow");
    assert_eq!(turn_ended(&mut ev).0, "end_turn");

    // One answer wins.
    let e = answer(&mut c, &dec.id, "reject").unwrap_err();
    assert_eq!(e.code(), Some(codes::CONFLICT));
    assert!(
        e.to_string().contains("already decided by owner via cli"),
        "{e}"
    );
    assert!(
        c.call::<DecisionList>(&Default::default())
            .unwrap()
            .is_empty()
    );

    // The decision and its answer are in the session log.
    let lines = c
        .call::<AgentLogs>(&LogsParams {
            name: "a".into(),
            follow: false,
            tail: None,
        })
        .unwrap()
        .lines;
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with(&format!("? decision {} (permission)", dec.id))),
        "{lines:#?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l == &format!("decision {}: allow by owner via cli", dec.id)),
        "{lines:#?}"
    );
}

#[test]
fn permission_times_out_to_deny() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    let mut s = spec(&d, "a");
    s.decisions = DecisionPolicy {
        timeout_secs: 1,
        // No recommended option on a permission, so this denies too.
        on_timeout: OnTimeout::Recommended,
    };
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "a", Some("permission"), false);
    let id = wait_event(&mut ev, |e| match e {
        Event::DecisionRequested { decision } => Some(decision.id.clone()),
        _ => None,
    });
    let a = wait_event(&mut ev, |e| match e {
        Event::DecisionResolved { answer, .. } => Some(answer.clone()),
        _ => None,
    });
    assert_eq!(a.by, "timeout");
    assert_eq!(a.option.as_deref(), Some("reject"));
    output(&mut ev, OutputStream::Tool, "t2 failed");
    output(&mut ev, OutputStream::Agent, "permission: reject");
    let e = answer(&mut c, &id, "allow").unwrap_err();
    assert!(
        e.to_string()
            .contains("already decided by timeout via daemon"),
        "{e}"
    );
}

#[test]
fn cancel_turn_and_waiting_permission() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "a"),
        move_here: false,
    })
    .unwrap();
    let e = c
        .call::<AgentCancel>(&NameParams { name: "a".into() })
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::NOT_RUNNING));

    run_with(&mut c, "a", Some("permission"), false);
    let id = wait_event(&mut ev, |e| match e {
        Event::DecisionRequested { decision } => Some(decision.id.clone()),
        _ => None,
    });
    c.call::<AgentCancel>(&NameParams { name: "a".into() })
        .unwrap();
    let a = wait_event(&mut ev, |e| match e {
        Event::DecisionResolved { answer, .. } => Some(answer.clone()),
        _ => None,
    });
    assert_eq!((a.by.as_str(), a.option), ("cancel", None));
    assert_eq!(turn_ended(&mut ev).0, "cancelled");
    assert!(
        answer(&mut c, &id, "allow")
            .unwrap_err()
            .to_string()
            .contains("already decided by cancel")
    );

    // The session keeps going after a cancel.
    prompt(&mut c, "a", "again");
    output(&mut ev, OutputStream::Agent, "echo: again");
}

fn next_decision(ev: &mut Client) -> cortadis_daemon_protocol::decision::Decision {
    wait_event(ev, |e| match e {
        Event::DecisionRequested { decision } => Some(decision.clone()),
        _ => None,
    })
}

fn answer_with(
    c: &mut Client,
    id: &str,
    option: Option<&str>,
    text: Option<&str>,
) -> Result<
    cortadis_daemon_protocol::decision::DecisionAnswer,
    cortadis_daemon_protocol::client::ClientError,
> {
    c.call::<DecisionAnswer>(&DecisionAnswerParams {
        id: id.into(),
        option: option.map(Into::into),
        text: text.map(Into::into),
        via: "cli".into(),
    })
}

#[test]
fn question_answered_from_the_cli_by_option_and_by_text() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "a"),
        move_here: false,
    })
    .unwrap();

    // AskUserQuestion as claude-agent-acp sends it.
    run_with(&mut c, "a", Some("ask"), false);
    let dec = next_decision(&mut ev);
    assert_eq!(dec.kind, DecisionKind::Question);
    assert_eq!(dec.prompt, "Which database should we use?");
    let labels: Vec<(&str, &str)> = dec
        .options
        .iter()
        .map(|o| (o.id.as_str(), o.label.as_str()))
        .collect();
    assert_eq!(labels, [("1", "Postgres (Recommended)"), ("2", "SQLite")]);
    assert_eq!(dec.options[1].description.as_deref(), Some("One file"));
    assert_eq!(dec.recommended.as_deref(), Some("1"));
    assert!(dec.allow_text);
    assert_eq!(
        answer(&mut c, &dec.id, "3").unwrap_err().code(),
        Some(codes::INVALID_PARAMS)
    );
    answer(&mut c, &dec.id, "2").unwrap();
    output(
        &mut ev,
        OutputStream::Agent,
        r#"answer: accept {"question_0":"SQLite"}"#,
    );
    assert_eq!(turn_ended(&mut ev).0, "end_turn");
    let e = answer(&mut c, &dec.id, "1").unwrap_err();
    assert!(
        e.to_string().contains("already decided by owner via cli"),
        "{e}"
    );

    // The same question answered in the user's own words.
    prompt(&mut c, "a", "ask");
    let dec = next_decision(&mut ev);
    answer_with(&mut c, &dec.id, None, Some("MySQL")).unwrap();
    output(
        &mut ev,
        OutputStream::Agent,
        r#"answer: accept {"question_0_custom":"MySQL"}"#,
    );

    // A free-text question as codex-acp sends request_user_input.
    prompt(&mut c, "a", "ask-text");
    let dec = next_decision(&mut ev);
    assert_eq!(dec.prompt, "What should the service be called?");
    assert!(dec.options.is_empty() && dec.allow_text);
    assert_eq!(
        dec.context.detail.as_deref(),
        Some("Codex needs your input to continue.")
    );
    answer_with(&mut c, &dec.id, None, Some("billing")).unwrap();
    output(
        &mut ev,
        OutputStream::Agent,
        r#"answer: accept {"name":"billing"}"#,
    );

    // The log has the question and its answer.
    let lines = c
        .call::<AgentLogs>(&LogsParams {
            name: "a".into(),
            follow: false,
            tail: None,
        })
        .unwrap()
        .lines;
    assert!(
        lines
            .iter()
            .any(|l| l == &format!("decision {}: \"billing\" by owner via cli", dec.id)),
        "{lines:#?}"
    );
}

#[test]
fn questions_time_out_to_the_recommended_option_or_cancel() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    let mut s = spec(&d, "a");
    s.decisions = DecisionPolicy {
        timeout_secs: 1,
        on_timeout: OnTimeout::Recommended,
    };
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "a", Some("ask"), false);
    let a = wait_event(&mut ev, |e| match e {
        Event::DecisionResolved { answer, .. } => Some(answer.clone()),
        _ => None,
    });
    assert_eq!((a.by.as_str(), a.option.as_deref()), ("timeout", Some("1")));
    output(
        &mut ev,
        OutputStream::Agent,
        r#"answer: accept {"question_0":"Postgres (Recommended)"}"#,
    );

    // No recommended option: cancelled.
    prompt(&mut c, "a", "ask-text");
    let a = wait_event(&mut ev, |e| match e {
        Event::DecisionResolved { answer, .. } => Some(answer.clone()),
        _ => None,
    });
    assert_eq!((a.by.as_str(), a.option.as_deref()), ("timeout", None));
    output(&mut ev, OutputStream::Agent, "answer: cancel null");

    // A plan times out to no (deny by default).
    let mut ev = subscribe(&d, "b");
    let mut s = spec(&d, "b");
    s.decisions.timeout_secs = 1;
    assert_eq!(s.decisions.on_timeout, OnTimeout::Deny);
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "b", Some("propose"), false);
    let a = wait_event(&mut ev, |e| match e {
        Event::DecisionResolved { answer, .. } => Some(answer.clone()),
        _ => None,
    });
    assert_eq!(
        (a.by.as_str(), a.option.as_deref()),
        ("timeout", Some("no"))
    );
    output(&mut ev, OutputStream::Agent, "plan: reject");
    assert_eq!(turn_ended(&mut ev).0, "cancelled");
}

#[test]
fn plan_approved_and_changed_from_the_cli() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "a"),
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "a", Some("propose"), false);
    let dec = next_decision(&mut ev);
    assert_eq!(dec.kind, DecisionKind::Plan);
    assert_eq!(
        dec.context.detail.as_deref(),
        Some("1. Add a cache\n2. Test it")
    );
    let ids: Vec<&str> = dec.options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, ["yes", "no", "changes"]);
    assert!(dec.allow_text);
    // permissions ask: the approve option that keeps edits asking.
    answer(&mut c, &dec.id, "yes").unwrap();
    output(&mut ev, OutputStream::Agent, "plan: exit-plan-default");
    assert_eq!(turn_ended(&mut ev).0, "end_turn");

    // Changes: rejected, and the changes are the next prompt of the same turn.
    prompt(&mut c, "a", "propose");
    let dec = next_decision(&mut ev);
    for (o, t) in [(Some("changes"), None), (None, Some("  "))] {
        assert_eq!(
            answer_with(&mut c, &dec.id, o, t).unwrap_err().code(),
            Some(codes::INVALID_PARAMS)
        );
    }
    answer_with(&mut c, &dec.id, Some("changes"), Some("use Redis")).unwrap();
    output(&mut ev, OutputStream::Agent, "plan: reject");
    output(&mut ev, OutputStream::Daemon, "-- revising the plan");
    output(&mut ev, OutputStream::Agent, "revising: use Redis");
    assert_eq!(turn_ended(&mut ev).0, "end_turn");
}

#[test]
fn codex_questions_and_plans_round_trip() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "a"),
        move_here: false,
    })
    .unwrap();

    // Two questions in one form, asked in order.
    run_with(&mut c, "a", Some("ask-codex"), false);
    let dec = next_decision(&mut ev);
    assert_eq!(dec.prompt, "Where to deploy?");
    assert_eq!(dec.options.len(), 2);
    assert_eq!(dec.recommended.as_deref(), Some("1"));
    assert_eq!(dec.context.extra["question"]["of"], 2);
    answer_with(&mut c, &dec.id, None, Some("canary")).unwrap();
    let dec = next_decision(&mut ev);
    assert_eq!(dec.prompt, "Which size?");
    assert!(!dec.allow_text);
    answer(&mut c, &dec.id, "2").unwrap();
    output(
        &mut ev,
        OutputStream::Agent,
        r#"answer: accept {"env":"None of the above","env_note":"canary","size":"Large"}"#,
    );

    // A question the harness withdraws leaves the queue.
    prompt(&mut c, "a", "ask-withdraw");
    output(&mut ev, OutputStream::Agent, "answer: cancel null");
    assert!(
        c.call::<DecisionList>(&Default::default())
            .unwrap()
            .is_empty()
    );

    prompt(&mut c, "a", "propose-codex");
    let dec = next_decision(&mut ev);
    assert_eq!(dec.kind, DecisionKind::Plan);
    answer(&mut c, &dec.id, "yes").unwrap();
    output(&mut ev, OutputStream::Agent, "plan: implement_plan");
    prompt(&mut c, "a", "propose-codex");
    let dec = next_decision(&mut ev);
    answer_with(&mut c, &dec.id, None, Some("again")).unwrap();
    output(&mut ev, OutputStream::Agent, "plan: revise_plan");
    let dec = next_decision(&mut ev);
    assert_eq!(dec.kind, DecisionKind::Plan);
    answer(&mut c, &dec.id, "no").unwrap();
    assert_eq!(turn_ended(&mut ev).0, "cancelled");
}

#[test]
fn cancel_settles_a_waiting_question() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "a"),
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "a", Some("ask"), false);
    let dec = next_decision(&mut ev);
    c.call::<AgentCancel>(&NameParams { name: "a".into() })
        .unwrap();
    assert_eq!(turn_ended(&mut ev).0, "cancelled");
    assert!(
        answer(&mut c, &dec.id, "1")
            .unwrap_err()
            .to_string()
            .contains("already decided by cancel")
    );
}

#[test]
fn next_run_resumes_the_harness_session() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "a"),
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "a", Some("one"), false);
    turn_ended(&mut ev);
    let first = get(&mut c, "a").session.unwrap().harness_session.unwrap();
    c.call::<AgentStop>(&NameParams { name: "a".into() })
        .unwrap();
    assert_eq!(
        get(&mut c, "a").harness_session.as_deref(),
        Some(first.as_str())
    );

    // Survives a daemon restart too.
    drop((c, ev));
    let d = d.restart_daemon();
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    run_with(&mut c, "a", Some("history"), false);
    output(&mut ev, OutputStream::Agent, "history: 1 prompts");
    let s = get(&mut c, "a").session.unwrap();
    assert!(s.resumed);
    assert_eq!(s.harness_session.as_deref(), Some(first.as_str()));
    // History replayed by session/load is not logged again. (The test
    // keychain lives in memory, so the log from before the restart is
    // unreadable now, like its transcripts.)
    let lines = c
        .call::<AgentLogs>(&LogsParams {
            name: "a".into(),
            follow: false,
            tail: None,
        })
        .unwrap()
        .lines;
    assert_eq!(
        lines.iter().filter(|l| *l == "echo: one").count(),
        0,
        "{lines:#?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("session/load, 2 updates replayed")),
        "{lines:#?}"
    );
    c.call::<AgentStop>(&NameParams { name: "a".into() })
        .unwrap();

    // --fresh starts over.
    run_with(&mut c, "a", Some("history"), true);
    output(&mut ev, OutputStream::Agent, "history: 0 prompts");
    let s = get(&mut c, "a").session.unwrap();
    assert!(!s.resumed);
    assert_ne!(s.harness_session.as_deref(), Some(first.as_str()));
}

#[test]
fn harness_without_load_starts_new_sessions() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    let mut s = spec(&d, "a");
    s.env.insert("FAKE_ACP_NO_LOAD".into(), "1".into());
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "a", Some("one"), false);
    turn_ended(&mut ev);
    c.call::<AgentStop>(&NameParams { name: "a".into() })
        .unwrap();
    run_with(&mut c, "a", Some("history"), false);
    output(&mut ev, OutputStream::Agent, "history: 0 prompts");
    assert!(!get(&mut c, "a").session.unwrap().resumed);
}

#[test]
fn resume_without_replay_when_offered() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    let mut s = spec(&d, "a");
    s.env.insert("FAKE_ACP_RESUME".into(), "1".into());
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "a", Some("one"), false);
    turn_ended(&mut ev);
    c.call::<AgentStop>(&NameParams { name: "a".into() })
        .unwrap();
    run_with(&mut c, "a", Some("history"), false);
    output(&mut ev, OutputStream::Daemon, "(session/resume)");
    output(&mut ev, OutputStream::Agent, "history: 1 prompts");
    assert!(get(&mut c, "a").session.unwrap().resumed);
}

#[test]
fn version_drift_pauses_the_agent() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut s = spec(&d, "a");
    s.env.insert("FAKE_ACP_VERSION".into(), "2.0.0".into());
    s.restart = RestartPolicy::UnlessStopped;
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "a", Some("hello"), false);
    let info = wait_for(10, || {
        Some(get(&mut c, "a")).filter(|i| i.state == AgentState::Paused)
    });
    assert!(
        info.paused
            .unwrap()
            .contains("newer than this daemon supports")
    );
    assert_eq!(info.last_exit.unwrap().reason, ExitReason::Paused);
    // Paused, not crash-looping.
    std::thread::sleep(std::time::Duration::from_millis(400));
    let info = get(&mut c, "a");
    assert_eq!((info.state, info.restarts), (AgentState::Paused, 0));
    // An ACP protocol mismatch pauses too.
    let mut s = spec(&d, "b");
    s.env.insert("FAKE_ACP_PROTOCOL".into(), "2".into());
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "b", None, false);
    let info = wait_for(10, || {
        Some(get(&mut c, "b")).filter(|i| i.state == AgentState::Paused)
    });
    assert!(info.paused.unwrap().contains("ACP protocol 2"));
}

#[test]
fn harness_without_adapter_is_refused_clearly() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut s = spec(&d, "a");
    s.harness = "aider".into();
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap();
    let e = c
        .call::<AgentRun>(&RunParams {
            name: "a".into(),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::UNSUPPORTED));
    assert!(e.to_string().contains("no adapter"), "{e}");
}

#[test]
fn harness_list_reports_all() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let list = c
        .call::<HarnessList>(&HarnessListParams::default())
        .unwrap();
    assert_eq!(list.len(), 21);
    assert_eq!(list[0].name, "claude-code");
    assert_eq!(list[1].name, "codex");
    assert_eq!(list[0].command, ["claude-agent-acp"]);
    assert_eq!(list[1].command, ["codex-acp"]);
    assert_eq!(list[1].protocol, HarnessProtocol::Acp);
    assert!(
        list[1]
            .install_hint
            .as_deref()
            .unwrap()
            .contains("@agentclientprotocol/codex-acp")
    );
    for h in &list {
        assert!(
            h.install_url.starts_with("https://") || h.configured,
            "{}",
            h.name
        );
    }
    let aider = list.iter().find(|h| h.name == "aider").unwrap();
    assert_eq!(aider.protocol, HarnessProtocol::None);
    assert!(!aider.ready);

    let fake = list.iter().find(|h| h.name == "fake").unwrap();
    assert!(fake.configured && fake.installed && fake.ready);
    assert_eq!(fake.signed_in, None);

    let list = c
        .call::<HarnessList>(&HarnessListParams { probe: true })
        .unwrap();
    let fake = list.iter().find(|h| h.name == "fake").unwrap();
    assert_eq!(fake.signed_in, Some(true));
    assert_eq!(fake.version.as_deref(), Some("1.0.0"));
    let caps = fake.capabilities.as_ref().unwrap();
    assert!(caps.load_session && caps.auth_status);
    assert_eq!(fake.support, VersionSupport::Supported);
}

/// The decision for the next permission request, answered with `option`.
fn answer_next(c: &mut Client, ev: &mut Client, option: &str) -> String {
    let dec = wait_event(ev, |e| match e {
        Event::DecisionRequested { decision } => Some(decision.clone()),
        _ => None,
    });
    answer(c, &dec.id, option).unwrap();
    dec.prompt
}

#[test]
fn ask_sets_the_harness_mode_so_permissions_become_decisions() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    // The harness starts in auto (local settings) and would ask no one.
    let s = spec(&d, "a");
    assert_eq!(s.permissions, Permissions::Ask);
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "a", Some("mode"), false);
    output(
        &mut ev,
        OutputStream::Daemon,
        "-- permission mode default (permissions ask)",
    );
    output(&mut ev, OutputStream::Agent, "mode: default");
    turn_ended(&mut ev);
    assert_eq!(
        get(&mut c, "a").session.unwrap().mode.as_deref(),
        Some("default")
    );

    prompt(&mut c, "a", "edit");
    assert_eq!(
        answer_next(&mut c, &mut ev, "allow"),
        "Allow Write notes.txt?"
    );
    output(&mut ev, OutputStream::Agent, "permission: allow");
    turn_ended(&mut ev);
    prompt(&mut c, "a", "permission");
    assert_eq!(
        answer_next(&mut c, &mut ev, "reject"),
        "Allow rm -rf build?"
    );
    output(&mut ev, OutputStream::Agent, "permission: reject");
    turn_ended(&mut ev);

    // A resumed session gets the mode set again.
    c.call::<AgentStop>(&NameParams { name: "a".into() })
        .unwrap();
    run_with(&mut c, "a", Some("mode"), false);
    output(&mut ev, OutputStream::Daemon, "resumed harness session");
    output(&mut ev, OutputStream::Agent, "mode: default");
}

#[test]
fn auto_edits_through_a_mode_config_option() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    let mut s = spec(&d, "a");
    s.env.insert("FAKE_ACP_MODES".into(), "config".into());
    s.env
        .insert("FAKE_ACP_INITIAL_MODE".into(), "bypassPermissions".into());
    s.permissions = Permissions::AutoEdits;
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "a", Some("edit"), false);
    output(
        &mut ev,
        OutputStream::Daemon,
        "-- permission mode acceptEdits (permissions auto-edits)",
    );
    output(
        &mut ev,
        OutputStream::Agent,
        "permission: not asked in acceptEdits",
    );
    turn_ended(&mut ev);
    // Commands still ask.
    prompt(&mut c, "a", "permission");
    answer_next(&mut c, &mut ev, "allow");
    output(&mut ev, OutputStream::Agent, "permission: allow");
}

#[test]
fn auto_asks_nothing() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    let mut s = spec(&d, "a");
    s.env
        .insert("FAKE_ACP_INITIAL_MODE".into(), "default".into());
    s.permissions = Permissions::Auto;
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "a", Some("permission"), false);
    output(
        &mut ev,
        OutputStream::Agent,
        "permission: not asked in bypassPermissions",
    );
    assert!(
        c.call::<DecisionList>(&Default::default())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn refused_mode_fails_closed_and_no_modes_is_noted() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = subscribe(&d, "a");
    let mut s = spec(&d, "a");
    s.env.insert("FAKE_ACP_REFUSE_MODE".into(), "1".into());
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "a", Some("permission"), false);
    output(
        &mut ev,
        OutputStream::Daemon,
        "cannot set permission mode default for permissions ask",
    );
    let info = wait_for(10, || {
        Some(get(&mut c, "a")).filter(|i| i.state == AgentState::Exited)
    });
    assert_eq!(info.last_exit.unwrap().reason, ExitReason::Crashed);

    let mut ev = subscribe(&d, "b");
    let mut s = spec(&d, "b");
    s.env.insert("FAKE_ACP_MODES".into(), "none".into());
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap();
    run_with(&mut c, "b", Some("hello"), false);
    output(&mut ev, OutputStream::Daemon, "offers no permission modes");
    output(&mut ev, OutputStream::Agent, "echo: hello");
    assert_eq!(get(&mut c, "b").session.unwrap().mode, None);
}

#[test]
fn harness_set_disables_and_enables() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "a"),
        move_here: false,
    })
    .unwrap();
    let off = c
        .call::<HarnessSet>(&HarnessSetParams {
            name: "fake".into(),
            enabled: Some(false),
        })
        .unwrap();
    assert!(!off.enabled && off.configured);
    let toml = std::fs::read_to_string(d.home.0.join("daemon.toml")).unwrap();
    assert!(toml.contains("enabled = false"), "{toml}");
    // The rest of the file is kept.
    assert!(toml.contains("restart_backoff_ms = 50"), "{toml}");
    let list = c
        .call::<HarnessList>(&HarnessListParams::default())
        .unwrap();
    assert!(!list.iter().find(|h| h.name == "fake").unwrap().enabled);
    assert!(list.iter().find(|h| h.name == "codex").unwrap().enabled);
    let e = c
        .call::<AgentRun>(&RunParams {
            name: "a".into(),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::HARNESS_DISABLED));

    // Built-in harnesses too; the setting survives a restart.
    c.call::<HarnessSet>(&HarnessSetParams {
        name: "codex".into(),
        enabled: Some(false),
    })
    .unwrap();
    let d = d.restart_daemon();
    let mut c = d.client();
    let list = c
        .call::<HarnessList>(&HarnessListParams::default())
        .unwrap();
    let codex = list.iter().find(|h| h.name == "codex").unwrap();
    assert!(!codex.enabled && !codex.configured);

    let on = c
        .call::<HarnessSet>(&HarnessSetParams {
            name: "fake".into(),
            enabled: Some(true),
        })
        .unwrap();
    assert!(on.enabled);
    c.call::<HarnessSet>(&HarnessSetParams {
        name: "codex".into(),
        enabled: Some(true),
    })
    .unwrap();
    let toml = std::fs::read_to_string(d.home.0.join("daemon.toml")).unwrap();
    assert!(!toml.contains("enabled"), "{toml}");
    assert!(!toml.contains("[harnesses.codex]"), "{toml}");
    run_with(&mut c, "a", None, false);

    let e = c
        .call::<HarnessSet>(&HarnessSetParams {
            name: "nope".into(),
            enabled: Some(false),
        })
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::NOT_FOUND));
}
