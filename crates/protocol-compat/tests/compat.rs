//! Backward-compatibility check.
//!
//! `protocol_current` is this checkout's `cortadis-daemon-protocol` (by
//! path): it stands in for "the current daemon". `protocol_old` is the last
//! version published to crates.io (pinned with `=PREV_VERSION` in
//! Cargo.toml, substituted by `scripts/protocol-compat-check.sh`): it stands
//! in for "a client built against the previous release".
//!
//! Each test builds a value with the *current* types, serializes it the way
//! the daemon would put it on the wire, and deserializes that same JSON with
//! the *old* types. If that fails, the current daemon sends something an
//! old, still-supported client can no longer parse: a real wire break, not
//! just a Rust-level semver break.

use protocol_current::agent::{AgentInfo, AgentSpec, AgentState};
use protocol_current::daemon::DaemonStatus;
use protocol_current::events::{Event, EventNotification};
use protocol_current::handshake::HelloResult;

fn sample_agent() -> AgentInfo {
    AgentInfo {
        spec: AgentSpec::new("demo", "claude-code", "/home/demo/project"),
        machine: "test-machine".into(),
        state: AgentState::Running,
        session: None,
        last_exit: None,
        restarts: 0,
        shells: 0,
        paused: None,
        harness_session: None,
        notes: Vec::new(),
        cortadis: None,
    }
}

#[test]
fn hello_handshake_round_trips() {
    let current = HelloResult {
        protocol_version: protocol_current::handshake::PROTOCOL_VERSION,
        min_protocol_version: protocol_current::handshake::MIN_PROTOCOL_VERSION,
        max_protocol_version: protocol_current::handshake::PROTOCOL_VERSION,
        daemon_version: "9.9.9".into(),
        pid: 4242,
    };
    let json = serde_json::to_string(&current).expect("serialize current HelloResult");

    let old: protocol_old::handshake::HelloResult =
        serde_json::from_str(&json).expect("an old client must still parse daemon.hello's reply");
    assert_eq!(old.pid, current.pid);
    assert_eq!(old.daemon_version, current.daemon_version);
}

#[test]
fn daemon_status_round_trips() {
    let current = DaemonStatus {
        pid: 123,
        version: "9.9.9".into(),
        protocol_version: protocol_current::handshake::PROTOCOL_VERSION,
        started_at: 1_700_000_000,
        uptime_secs: 3600,
        socket: "/home/demo/.config/cortadis/daemon.sock".into(),
        config_dir: "/home/demo/.config/cortadis".into(),
        machine: "test-machine".into(),
        agents_total: 2,
        agents_running: 1,
        agents_queued: 0,
        max_running: 4,
        keychain: "os".into(),
        account: None,
        link: Default::default(),
    };
    let json = serde_json::to_string(&current).expect("serialize current DaemonStatus");

    let old: protocol_old::daemon::DaemonStatus = serde_json::from_str(&json)
        .expect("an old client must still parse daemon.status's reply");
    assert_eq!(old.pid, current.pid);
    assert_eq!(old.machine, current.machine);
    assert_eq!(old.agents_running, current.agents_running);
}

#[test]
fn agent_list_round_trips() {
    let current = vec![sample_agent(), sample_agent()];
    let json = serde_json::to_string(&current).expect("serialize current agent.list reply");

    let old: Vec<protocol_old::agent::AgentInfo> =
        serde_json::from_str(&json).expect("an old client must still parse agent.list's reply");
    assert_eq!(old.len(), current.len());
    assert_eq!(old[0].spec.name, current[0].spec.name);
    assert_eq!(old[0].machine, current[0].machine);
}

#[test]
fn agent_event_round_trips() {
    let current = EventNotification {
        subscription: 7,
        event: Event::AgentUpdated {
            agent: sample_agent(),
        },
    };
    let json = serde_json::to_string(&current).expect("serialize current agent event");

    let old: protocol_old::events::EventNotification =
        serde_json::from_str(&json).expect("an old client must still parse an agent event");
    assert_eq!(old.subscription, current.subscription);
    match old.event {
        protocol_old::events::Event::AgentUpdated { agent } => {
            assert_eq!(agent.spec.name, "demo");
        }
        other => panic!("expected AgentUpdated, got {other:?}"),
    }
}
