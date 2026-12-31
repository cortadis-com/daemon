#![cfg(unix)]
mod common;

use std::io::Read;
use std::os::unix::fs::PermissionsExt;

use common::*;
use cortadis_daemon_protocol::client::{Client, ClientError};
use cortadis_daemon_protocol::events::{Event, EventNotification, SubscribeParams, Topic};
use cortadis_daemon_protocol::handshake::{HelloParams, VersionMismatch};
use cortadis_daemon_protocol::methods::{DaemonStatus, DaemonVersion, Hello, Subscribe};
use cortadis_daemon_protocol::rpc::codes;
use cortadis_daemon_protocol::{MIN_PROTOCOL_VERSION, PROTOCOL_VERSION};

#[test]
fn serves_status_and_version() {
    let d = TestDaemon::start();
    let mut c = d.client();
    let v = c.call::<DaemonVersion>(&()).unwrap();
    assert_eq!(v.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(v.protocol_version, PROTOCOL_VERSION);
    let s = c.call::<DaemonStatus>(&()).unwrap();
    assert_eq!(s.pid, d.pid());
    assert_eq!(s.keychain, "memory");
    assert_eq!(s.config_dir, d.home.0.display().to_string());
}

#[test]
fn second_instance_refuses() {
    let d = TestDaemon::start();
    let out = command(&d.home.0).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(&format!("already running (pid {})", d.pid())),
        "stderr: {err}"
    );
    // The first daemon is unaffected.
    d.client().call::<DaemonStatus>(&()).unwrap();
}

#[test]
fn socket_is_user_only() {
    let d = TestDaemon::start();
    let mode = std::fs::metadata(d.home.socket())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let dir = std::fs::metadata(&d.home.0).unwrap().permissions().mode();
    assert_eq!(dir & 0o777, 0o700);
}

#[test]
fn methods_need_handshake() {
    let d = TestDaemon::start();
    let mut c = Client::connect_raw(d.home.socket()).unwrap();
    let e = c.call::<DaemonStatus>(&()).unwrap_err();
    assert_eq!(e.code(), Some(codes::HANDSHAKE_REQUIRED));
    c.call::<Hello>(&HelloParams::new("t")).unwrap();
    c.call::<DaemonStatus>(&()).unwrap();
    let e = c.call::<Hello>(&HelloParams::new("t")).unwrap_err();
    assert_eq!(e.code(), Some(codes::ALREADY_HANDSHAKEN));
}

fn hello(d: &TestDaemon, min: u32, max: u32) -> Result<u32, ClientError> {
    let mut c = Client::connect_raw(d.home.socket()).unwrap();
    c.call::<Hello>(&HelloParams {
        client: "t".into(),
        protocol_version: max,
        min_protocol_version: min,
    })
    .map(|h| h.protocol_version)
}

fn mismatch(e: ClientError) -> VersionMismatch {
    match e {
        ClientError::Rpc(r) => {
            assert_eq!(r.code, codes::VERSION_UNSUPPORTED);
            serde_json::from_value(r.data.unwrap()).unwrap()
        }
        other => panic!("{other}"),
    }
}

#[test]
fn old_client_new_daemon() {
    let d = TestDaemon::start();
    // A client that only speaks versions below the daemon's minimum.
    let m = mismatch(hello(&d, 0, MIN_PROTOCOL_VERSION - 1).unwrap_err());
    assert!(!m.daemon_too_old());
    assert_eq!(m.daemon_min, MIN_PROTOCOL_VERSION);
    // A client whose range reaches the daemon's minimum gets served.
    assert_eq!(
        hello(&d, 0, MIN_PROTOCOL_VERSION).unwrap(),
        MIN_PROTOCOL_VERSION
    );
}

#[test]
fn protocol_1_clients_are_told_to_upgrade() {
    let d = TestDaemon::start();
    // Version 1 clients cannot decode paused states or the ACP streams.
    let m = mismatch(hello(&d, 1, 1).unwrap_err());
    assert_eq!((m.daemon_min, m.daemon_max), (2, PROTOCOL_VERSION));
    assert!(m.message().contains("upgrade the client"));
    // A client that speaks 1 and 2 gets 2.
    assert_eq!(hello(&d, 1, 2).unwrap(), 2);
}

#[test]
fn new_client_old_daemon() {
    let d = TestDaemon::start();
    // Newer client that can fall back: compatible subset.
    assert_eq!(
        hello(&d, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION + 5).unwrap(),
        PROTOCOL_VERSION
    );
    // Newer client that cannot: told to upgrade the daemon.
    let m = mismatch(hello(&d, PROTOCOL_VERSION + 1, PROTOCOL_VERSION + 5).unwrap_err());
    assert!(m.daemon_too_old());
    assert!(m.message().contains("upgrade the daemon"));
}

#[test]
fn bad_input_gets_errors() {
    let d = TestDaemon::start();
    let mut c = d.client();
    c.send_line("{not json").unwrap();
    let line = c.read_line().unwrap();
    assert!(line.contains(&codes::PARSE_ERROR.to_string()), "{line}");
    let e = c
        .call_raw("nope.nope", serde_json::Value::Null)
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::METHOD_NOT_FOUND));
    // Connection still usable.
    c.call::<DaemonStatus>(&()).unwrap();
}

#[test]
fn shutdown_event_and_clean_exit() {
    let d = TestDaemon::start();
    let mut c = d.client();
    let sub = c
        .call::<Subscribe>(&SubscribeParams {
            topics: vec![Topic::Daemon],
            agent: None,
        })
        .unwrap();
    d.signal(libc::SIGTERM);
    let n = c.next_notification().unwrap();
    assert_eq!(n.method, "event");
    let ev: EventNotification = serde_json::from_value(n.params).unwrap();
    assert_eq!(ev.subscription, sub.subscription);
    assert_eq!(ev.event, Event::DaemonShuttingDown);
    let (home, st) = d.stop();
    assert!(st.success());
    assert!(!home.socket().exists());
}

#[test]
fn restarts_after_crash_with_stale_socket() {
    let mut d = TestDaemon::start();
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    assert!(d.home.socket().exists());
    let home = std::mem::replace(&mut d.home, Home(std::path::PathBuf::new()));
    drop(d);
    let d = TestDaemon::start_in(home);
    d.client().call::<DaemonStatus>(&()).unwrap();
}

#[test]
fn writes_json_logs() {
    let d = TestDaemon::start();
    d.client().call::<DaemonStatus>(&()).unwrap();
    let (home, _) = d.stop();
    let mut s = String::new();
    std::fs::File::open(home.0.join("logs/daemon.log"))
        .unwrap()
        .read_to_string(&mut s)
        .unwrap();
    let first: serde_json::Value = serde_json::from_str(s.lines().next().unwrap()).unwrap();
    assert_eq!(first["level"], "info");
    assert!(first["msg"].as_str().unwrap().contains("started"));
}
