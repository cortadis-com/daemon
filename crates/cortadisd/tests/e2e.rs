//! End-to-end: the real daemon binary, a temp home, a Cortadis server, and
//! the fake ACP agent. Plain `cargo test` skips this; set `CORTADIS_E2E=1`.
//!
//! Fake-server mode (CI) starts the in-process fake from `tests/link.rs`.
//! Set `CORTADIS_E2E_URL` to run the same scenario against a real local
//! server (`CORTADIS_E2E_TOKEN`, `CORTADIS_E2E_ROOM`; optional
//! `CORTADIS_E2E_HANDLE`, `CORTADIS_E2E_SOCKET`).

#![cfg(unix)]

mod common;

use common::fake::*;
use common::*;
use cortadis_daemon_protocol::agent::{
    AgentSpec, AgentState, CreateParams, LogsParams, NameParams, RoomParams, RunParams,
};
use cortadis_daemon_protocol::daemon::LinkState;
use cortadis_daemon_protocol::methods::{
    AgentCreate, AgentGet, AgentJoin, AgentLogs, AgentRun, DaemonStatus, TranscriptList,
};
use cortadis_daemon_protocol::transcript::TranscriptListParams;
use serde_json::{Value, json};

#[test]
fn daemon_hears_replies_passes_answers_a_card_and_writes_a_transcript() {
    if std::env::var("CORTADIS_E2E").ok().as_deref() != Some("1") {
        eprintln!("skipping e2e (set CORTADIS_E2E=1)");
        return;
    }
    match std::env::var("CORTADIS_E2E_URL") {
        Ok(url) if !url.is_empty() => real_server(&url),
        _ => fake_server(),
    }
}

fn fake_server() {
    let (shared, http_port, ws_port) = start_fake();
    let api = format!("http://127.0.0.1:{http_port}");
    let (status, signed) = http_json(
        &api,
        "POST",
        "/auth/dev",
        None,
        Some(&json!({"handle": "ada"})),
    );
    assert_eq!(status, 200, "{signed}");
    let token = signed["token"].as_str().unwrap_or(PERSON).to_string();
    let d = start_daemon(
        &api,
        &format!("ws://127.0.0.1:{ws_port}/v1/socket"),
        &token,
        "ada",
    );
    wait_linked(&d);
    let room = shared.lock().unwrap().room.clone();
    let name = "rev";
    create_and_run(&d, name, "#eng");
    wait_for(20, || {
        (!frames(&shared, "subscribe").is_empty()).then_some(())
    });
    let handle = agent_handle(&d, name);
    run_scenario(
        &d,
        name,
        &handle,
        |_| room_messages(http_port, &room),
        |body| {
            post_as_person(http_port, &room, body);
        },
    );
}

fn real_server(api: &str) {
    let token = std::env::var("CORTADIS_E2E_TOKEN").unwrap_or_else(|_| {
        let (status, signed) = http_json(
            api,
            "POST",
            "/auth/dev",
            None,
            Some(&json!({"handle": "ada"})),
        );
        assert_eq!(status, 200, "dev login on {api}: {signed}");
        signed["token"].as_str().unwrap_or("").to_string()
    });
    assert!(!token.is_empty(), "CORTADIS_E2E_TOKEN or /auth/dev");
    let handle = std::env::var("CORTADIS_E2E_HANDLE").unwrap_or_else(|_| "ada".into());
    let room_want = std::env::var("CORTADIS_E2E_ROOM").expect("CORTADIS_E2E_ROOM");
    let socket = std::env::var("CORTADIS_E2E_SOCKET").unwrap_or_else(|_| socket_for(api));
    let d = start_daemon(api, &socket, &token, &handle);
    wait_linked(&d);
    let room = resolve_room(api, &token, &room_want);
    let name = format!("e2e{}", std::process::id());
    create_and_run(&d, &name, &format!("#{room_want}"));
    d.client()
        .call::<AgentJoin>(&RoomParams {
            name: name.clone(),
            room: room.clone(),
        })
        .ok();
    let agent_handle = agent_handle(&d, &name);
    let api_owned = api.to_string();
    let token_get = token.clone();
    let room_get = room.clone();
    run_scenario(
        &d,
        &name,
        &agent_handle,
        move |_| {
            let (_, page) = http_json(
                &api_owned,
                "GET",
                &format!("/v1/rooms/{room_get}/messages?limit=200"),
                Some(&token_get),
                None,
            );
            page["messages"].as_array().cloned().unwrap_or_default()
        },
        {
            let api = api.to_string();
            let token = token.clone();
            let room = room.clone();
            move |body| {
                let (status, reply) = http_json(
                    &api,
                    "POST",
                    &format!("/v1/rooms/{room}/messages"),
                    Some(&token),
                    Some(&body),
                );
                assert!((200..300).contains(&status), "{reply}");
            }
        },
    );
}

fn socket_for(api: &str) -> String {
    format!(
        "{}/v1/socket",
        api.trim_end_matches('/')
            .replacen("https://", "wss://", 1)
            .replacen("http://", "ws://", 1)
    )
}

fn start_daemon(api: &str, socket: &str, token: &str, handle: &str) -> TestDaemon {
    let home = Home::new();
    let creds = home.0.join("cli");
    std::fs::create_dir_all(&creds).unwrap();
    std::fs::write(
        creds.join("credentials.toml"),
        format!("token = \"{token}\"\nhandle = \"{handle}\"\n"),
    )
    .unwrap();
    home.write(
        "daemon.toml",
        &fake_config(&format!(
            "machine = \"e2e\"\n[cortadis]\napi_url = \"{api}\"\nsocket_url = \"{socket}\"\nreconnect_min_ms = 200\nreconnect_max_ms = 1000\n"
        )),
    );
    let creds_s = creds.display().to_string();
    let home_s = home.0.display().to_string();
    TestDaemon::start_with(
        home,
        &[
            ("CORTADIS_LINK", "on"),
            ("CORTADIS_CONFIG_DIR", &creds_s),
            ("HOME", &home_s),
        ],
    )
}

fn wait_linked(d: &TestDaemon) {
    wait_for(20, || {
        d.client()
            .call::<DaemonStatus>(&())
            .ok()
            .filter(|s| s.link.state == LinkState::Connected)
            .map(|_| ())
    });
    let st = d.client().call::<DaemonStatus>(&()).unwrap();
    assert_eq!(st.link.state, LinkState::Connected, "{st:?}");
    assert!(st.account.is_some(), "{st:?}");
}

fn create_and_run(d: &TestDaemon, name: &str, room: &str) {
    let mut spec = AgentSpec::new(name, "fake", d.project(name));
    spec.rooms = vec![room.into()];
    spec.env
        .insert("FAKE_ACP_STATE".into(), d.project("fake-state"));
    d.client()
        .call::<AgentCreate>(&CreateParams {
            spec,
            move_here: false,
        })
        .unwrap();
    d.client()
        .call::<AgentRun>(&RunParams {
            name: name.into(),
            ..Default::default()
        })
        .unwrap();
    wait_for(30, || {
        (d.client()
            .call::<AgentGet>(&NameParams { name: name.into() })
            .unwrap()
            .state
            == AgentState::Running)
            .then_some(())
    });
}

fn agent_handle(d: &TestDaemon, name: &str) -> String {
    d.client()
        .call::<AgentGet>(&NameParams { name: name.into() })
        .unwrap()
        .cortadis
        .map(|c| c.handle)
        .unwrap_or_else(|| format!("@ada/{name}"))
}

fn agent_log(d: &TestDaemon, name: &str) -> String {
    d.client()
        .call::<AgentLogs>(&LogsParams {
            name: name.into(),
            follow: false,
            tail: None,
        })
        .map(|r| r.lines.join("\n"))
        .unwrap_or_default()
}

fn resolve_room(api: &str, token: &str, want: &str) -> String {
    let want = want.trim_start_matches('#');
    let (_, page) = http_json(api, "GET", "/v1/rooms", Some(token), None);
    page["rooms"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["id"] == want || r["name"] == want)
        .and_then(|r| r["id"].as_str().map(str::to_string))
        .unwrap_or_else(|| want.to_string())
}

fn run_scenario(
    d: &TestDaemon,
    name: &str,
    handle: &str,
    messages: impl Fn(()) -> Vec<Value>,
    post: impl Fn(Value),
) {
    // A plain room message is heard.
    post(json!({"type": "text", "body": {"text": "history of the build"}}));
    let log = wait_for(30, || {
        let log = agent_log(d, name);
        log.contains("history of the build").then_some(log)
    });
    assert!(log.contains("history of the build"), "{log}");
    wait_for(30, || {
        (agent_log(d, name).matches("-- turn ended").count() >= 1).then_some(())
    });

    // A mention gets a reply posted.
    post(json!({
        "type": "text",
        "body": {"text": format!("reply on it {handle}")},
    }));
    let reply = wait_for(30, || {
        messages(()).into_iter().find(|m| {
            m["from_handle"].as_str() == Some(handle)
                && m.pointer("/body/text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.contains("on it"))
        })
    });
    assert!(
        reply
            .pointer("/body/text")
            .and_then(Value::as_str)
            .is_some(),
        "{reply}"
    );
    wait_for(30, || {
        (agent_log(d, name).matches("-- turn ended").count() >= 2).then_some(())
    });

    // An irrelevant message gets a pass: nothing new posted by the agent.
    let before = messages(())
        .iter()
        .filter(|m| m["from_handle"].as_str() == Some(handle))
        .count();
    let passes_before = agent_log(d, name).matches("-- passed in").count();
    post(json!({"type": "text", "body": {"text": "pass on the weather"}}));
    let log = wait_for(30, || {
        let log = agent_log(d, name);
        (log.matches("-- passed in").count() > passes_before).then_some(log)
    });
    assert!(log.contains("pass"), "{log}");
    std::thread::sleep(std::time::Duration::from_millis(500));
    let after = messages(())
        .iter()
        .filter(|m| m["from_handle"].as_str() == Some(handle))
        .count();
    assert_eq!(after, before, "pass posted a reply: {:?}", messages(()));
    wait_for(30, || {
        (agent_log(d, name).matches("-- turn ended").count() >= 3).then_some(())
    });

    // A decision card is posted, answered in the room, and the agent continues.
    post(json!({
        "type": "text",
        "body": {"text": format!("permission to clean the build {handle}")},
    }));
    let card = wait_for(30, || {
        messages(()).into_iter().find(|m| {
            m.pointer("/body/block").and_then(Value::as_str) == Some("approval")
                || m["client_id"]
                    .as_str()
                    .is_some_and(|c| c.starts_with("decision:"))
        })
    });
    let card_id = card["id"].as_str().expect("card id").to_string();
    post(json!({
        "type": "action",
        "correlation_id": card_id,
        "body": {"action": "approve"},
    }));
    let log = wait_for(30, || {
        let log = agent_log(d, name);
        (log.contains("permission: allow") || log.contains("allow")).then_some(log)
    });
    assert!(
        log.contains("permission: allow") || log.contains("allow"),
        "{log}"
    );

    // The transcript is written.
    let list = d
        .client()
        .call::<TranscriptList>(&TranscriptListParams { agent: name.into() })
        .unwrap();
    assert!(!list.is_empty(), "no transcript for {name}");
    assert!(list[0].records > 0, "{list:?}");
}
