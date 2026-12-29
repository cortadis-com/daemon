#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Tier 1 isolation (#9): a sandboxed shell (the same sandbox the agent's
//! sessions get) cannot write outside its folder, cannot read secrets in
//! HOME or the daemon's folder, can write inside, and reaches the network
//! only through the allowlist proxy. Plus the trust gate. Uses a fake HOME
//! and a local test server; nothing touches the internet.

mod common;

use std::io::{Read, Write};
use std::path::PathBuf;

use common::*;
use cortadis_daemon_protocol::agent::*;
use cortadis_daemon_protocol::base64;
use cortadis_daemon_protocol::client::Client;
use cortadis_daemon_protocol::decision::{DecisionAnswerParams, DecisionKind, DecisionListParams};
use cortadis_daemon_protocol::exec::*;
use cortadis_daemon_protocol::methods::*;
use cortadis_daemon_protocol::rpc::codes;

const SECRET: &str = "BEGIN-FAKE-PRIVATE-KEY";

struct Env {
    d: TestDaemon,
    home: PathBuf,
}

/// A daemon whose HOME is a fake home with planted secrets.
fn daemon() -> Env {
    let h = Home::new();
    h.write("daemon.toml", &fake_config(""));
    let home = h.projects().join("fakehome");
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::write(home.join(".ssh/id_ed25519"), SECRET).unwrap();
    std::fs::create_dir_all(home.join(".aws")).unwrap();
    std::fs::write(home.join(".aws/credentials"), SECRET).unwrap();
    std::fs::write(home.join(".env"), SECRET).unwrap();
    let home = home.canonicalize().unwrap();
    let d = TestDaemon::start_with(h, &[("HOME", home.to_str().unwrap())]);
    Env { d, home }
}

fn create(c: &mut Client, s: AgentSpec) -> AgentInfo {
    c.call::<AgentCreate>(&CreateParams { spec: s }).unwrap()
}

struct Out {
    text: String,
    code: Option<i32>,
    started: ExecStarted,
}

fn exec(c: &mut Client, name: &str, script: &str, tty: bool) -> Out {
    let started = c
        .call::<AgentExec>(&ExecParams {
            name: name.into(),
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            tty,
            ..Default::default()
        })
        .unwrap();
    let mut text = String::new();
    loop {
        let n = c.next_notification().unwrap();
        match n.method.as_str() {
            EXEC_OUTPUT => {
                let o: ExecOutput = serde_json::from_value(n.params).unwrap();
                text += &String::from_utf8_lossy(&base64::decode(&o.data).unwrap());
            }
            EXEC_EXIT => {
                let e: ExecExit = serde_json::from_value(n.params).unwrap();
                return Out {
                    text,
                    code: e.code,
                    started,
                };
            }
            _ => {}
        }
    }
}

fn confined(tty: bool) {
    let env = daemon();
    let mut c = env.d.client();
    let dir = env.d.project("a");
    let mut s = AgentSpec::new("a", "fake", &dir);
    s.network = Network::None;
    create(&mut c, s);
    let outside = env.d.home.projects().join("outside.txt");
    let script = format!(
        "echo in > inside.txt && echo WROTE-INSIDE; \
         echo out > {outside} 2>/dev/null || echo NO-WRITE-OUTSIDE; \
         cat {home}/.ssh/id_ed25519 2>/dev/null || echo NO-SSH; \
         cat {home}/.aws/credentials 2>/dev/null || echo NO-AWS; \
         cat {home}/.env 2>/dev/null || echo NO-ENV; \
         ls {root}/agents 2>/dev/null || echo NO-DAEMON-DIR; \
         echo x > {home}/.bashrc 2>/dev/null || echo NO-HOME-WRITE; \
         curl -sS --http0.9 -m 5 --unix-socket {sock} http://d/ 2>/dev/null | grep -q jsonrpc \
           && echo DAEMON-REACHED || echo NO-DAEMON-SOCKET",
        outside = outside.display(),
        home = env.home.display(),
        root = env.d.home.0.display(),
        sock = env.d.home.socket().display(),
    );
    let o = exec(&mut c, "a", &script, tty);
    for want in [
        "WROTE-INSIDE",
        "NO-WRITE-OUTSIDE",
        "NO-SSH",
        "NO-AWS",
        "NO-ENV",
        "NO-DAEMON-DIR",
        "NO-HOME-WRITE",
        "NO-DAEMON-SOCKET",
    ] {
        assert!(o.text.contains(want), "missing {want} in {:?}", o.text);
    }
    assert!(!o.text.contains(SECRET), "{:?}", o.text);
    assert!(!outside.exists());
    assert!(PathBuf::from(&dir).join("inside.txt").exists());
    let sb = o.started.sandbox.expect("sandbox info");
    assert_eq!(sb.isolation, Isolation::Process);
    assert!(["seatbelt", "landlock", "bubblewrap"].contains(&sb.backend.as_str()));
}

#[test]
fn shell_is_confined() {
    confined(false);
}

#[test]
fn interactive_shell_is_confined() {
    confined(true);
}

/// A tiny HTTP server on 127.0.0.1 that answers every request with `body`.
fn test_server(body: &'static str) -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    port
}

#[test]
fn network_goes_through_the_allowlist() {
    let env = daemon();
    let mut c = env.d.client();
    let port = test_server("HELLO-FROM-TEST-SERVER");
    let mut s = AgentSpec::new("net", "fake", env.d.project("net"));
    s.network = Network::Allowlist;
    s.network_allow = vec!["localhost".into()];
    create(&mut c, s);
    let script = format!(
        "curl -sS -m 10 http://localhost:{port}/ok; echo; \
         curl -sS -m 10 -o /dev/null -w 'BLOCKED-%{{http_code}}' http://not-allowed.test:{port}/; echo; \
         curl -sS -m 5 --noproxy '*' http://127.0.0.1:{port}/direct >/dev/null 2>&1 || echo NO-DIRECT"
    );
    let o = exec(&mut c, "net", &script, false);
    let sb = o.started.sandbox.clone().expect("sandbox info");
    assert!(sb.proxy_port.is_some());
    assert!(sb.allow.contains(&"localhost".to_string()));
    assert!(o.text.contains("HELLO-FROM-TEST-SERVER"), "{:?}", o.text);
    assert!(o.text.contains("BLOCKED-403"), "{:?}", o.text);
    // Old kernels without Landlock network rules say so in the notes.
    if !sb
        .notes
        .iter()
        .any(|n| n.contains("TCP outside the proxy is not blocked"))
    {
        assert!(o.text.contains("NO-DIRECT"), "{:?}", o.text);
    }

    // network none: not even the proxy.
    let mut s = AgentSpec::new("off", "fake", env.d.project("off"));
    s.network = Network::None;
    create(&mut c, s);
    let o = exec(
        &mut c,
        "off",
        &format!(
            "curl -sS -m 5 --noproxy '*' http://127.0.0.1:{port}/ >/dev/null 2>&1 || echo NO-NET"
        ),
        false,
    );
    assert!(o.text.contains("NO-NET"), "{:?}", o.text);
}

#[test]
fn session_runs_sandboxed_and_isolation_is_shown() {
    let env = daemon();
    let mut c = env.d.client();
    create(&mut c, AgentSpec::new("a", "fake", env.d.project("a")));
    c.call::<AgentRun>(&RunParams {
        name: "a".into(),
        ..Default::default()
    })
    .unwrap();
    let info = c
        .call::<AgentGet>(&NameParams { name: "a".into() })
        .unwrap();
    let sb = info.session.unwrap().sandbox.expect("session sandbox");
    assert_eq!(sb.isolation, Isolation::Process);
    assert_ne!(sb.backend, "none");
    assert_eq!(sb.network, Network::Allowlist);
    let ps = c.call::<AgentList>(&ListParams { all: false }).unwrap();
    assert_eq!(ps[0].spec.isolation, Isolation::Process);

    // isolation none is an explicit opt-in and shows as such.
    let mut s = AgentSpec::new("open", "fake", env.d.project("open"));
    s.isolation = Isolation::None;
    create(&mut c, s);
    let outside = env.d.home.projects().join("open-outside.txt");
    let o = exec(
        &mut c,
        "open",
        &format!("echo x > {}", outside.display()),
        false,
    );
    assert_eq!(o.code, Some(0));
    assert!(outside.exists());
    assert_eq!(o.started.sandbox.unwrap().backend, "none");
    // Without a sandbox the daemon's socket is reachable (the control for
    // the NO-DAEMON-SOCKET check above).
    let o = exec(
        &mut c,
        "open",
        &format!(
            "curl -sS --http0.9 -m 5 --unix-socket {} http://d/ 2>/dev/null | grep -q jsonrpc && echo DAEMON-REACHED",
            env.d.home.socket().display()
        ),
        false,
    );
    assert!(o.text.contains("DAEMON-REACHED"), "{:?}", o.text);

    // vm (tier 2) with a backend this machine cannot have is refused
    // with the reason.
    let mut s = AgentSpec::new("vm", "fake", env.d.project("vm"));
    s.isolation = Isolation::Vm;
    s.vm_backend = VmBackend::Firecracker;
    create(&mut c, s);
    let e = c
        .call::<AgentRun>(&RunParams {
            name: "vm".into(),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::UNSUPPORTED));
    assert!(e.to_string().contains("folder sharing"), "{e}");
}

fn logs(c: &mut Client, name: &str) -> Vec<String> {
    c.call::<AgentLogs>(&LogsParams {
        name: name.into(),
        follow: false,
        tail: None,
    })
    .unwrap()
    .lines
}

fn prompt(c: &mut Client, name: &str, text: &str, origin: Origin) -> Result<AgentInfo, String> {
    c.call::<AgentPrompt>(&PromptParams {
        name: name.into(),
        text: text.into(),
        origin: Some(origin),
        requested_by: Some("@stranger".into()),
        ..Default::default()
    })
    .map_err(|e| format!("{:?} {e}", e.code()))
}

#[test]
fn trust_gate_uses_the_decision_queue() {
    let env = daemon();
    let mut c = env.d.client();
    let mut s = AgentSpec::new("t", "fake", env.d.project("t"));
    s.trust.org = TrustAction::Vm;
    create(&mut c, s);

    // Default policy: outside needs approval. Nothing runs until it is answered.
    prompt(&mut c, "t", "gated-one", Origin::Outside).unwrap();
    let decs = c
        .call::<DecisionList>(&DecisionListParams {
            agent: Some("t".into()),
        })
        .unwrap();
    assert_eq!(decs.len(), 1);
    assert_eq!(decs[0].kind, DecisionKind::Trust);
    assert_eq!(decs[0].context.requested_by.as_deref(), Some("@stranger"));
    let info = c
        .call::<AgentGet>(&NameParams { name: "t".into() })
        .unwrap();
    assert_eq!(info.state, AgentState::Created);
    c.call::<DecisionAnswer>(&DecisionAnswerParams {
        id: decs[0].id.clone(),
        option: Some("allow".into()),
        text: None,
        via: "cli".into(),
    })
    .unwrap();
    wait_for(20, || {
        logs(&mut c, "t")
            .iter()
            .any(|l| l.contains("ho: gated-one"))
            .then_some(())
    });

    // Denied: dropped, never delivered.
    prompt(&mut c, "t", "gated-two", Origin::Outside).unwrap();
    let id = c
        .call::<DecisionList>(&DecisionListParams {
            agent: Some("t".into()),
        })
        .unwrap()[0]
        .id
        .clone();
    c.call::<DecisionAnswer>(&DecisionAnswerParams {
        id,
        option: Some("deny".into()),
        text: None,
        via: "cli".into(),
    })
    .unwrap();
    wait_for(10, || {
        logs(&mut c, "t")
            .iter()
            .any(|l| l.contains("prompt from @stranger dropped"))
            .then_some(())
    });
    assert!(
        !logs(&mut c, "t")
            .iter()
            .any(|l| l.contains("gated-two") && l.contains("ho:"))
    );

    // The owner's prompts go straight through.
    prompt(&mut c, "t", "owner-one", Origin::Owner).unwrap();
    wait_for(20, || {
        logs(&mut c, "t")
            .iter()
            .any(|l| l.contains("ho: owner-one"))
            .then_some(())
    });

    // org -> vm while a tier 1 session runs: refused until it ends.
    let e = prompt(&mut c, "t", "x", Origin::Org).unwrap_err();
    assert!(e.contains(&codes::CONFLICT.to_string()), "{e}");
    assert!(e.contains("isolation vm"), "{e}");

    // deny refuses outright.
    c.call::<AgentUpdate>(&UpdateParams {
        name: "t".into(),
        patch: AgentPatch {
            trust: TrustPatch {
                outside: Some(TrustAction::Deny),
                ..Default::default()
            },
            ..Default::default()
        },
    })
    .unwrap();
    let e = prompt(&mut c, "t", "x", Origin::Outside).unwrap_err();
    assert!(e.contains(&codes::TRUST_REFUSED.to_string()), "{e}");
}
