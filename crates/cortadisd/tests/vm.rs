#![cfg(unix)]
//! Tier 2 isolation (#19) with the Docker backend: a shell in the agent's
//! container cannot write outside its folder, cannot see secrets, reaches
//! the network only as the spec says, and `exec -it` works. Sessions run in
//! the same container as shells and the container goes when they end.
//!
//! Needs a working `docker` (GitHub's Linux runners have one). Without it
//! every test here returns early and says so. The runner image is built
//! once per test run.

mod common;

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use common::*;
use cortadis_daemon_protocol::agent::*;
use cortadis_daemon_protocol::base64;
use cortadis_daemon_protocol::client::Client;
use cortadis_daemon_protocol::exec::*;
use cortadis_daemon_protocol::methods::*;
use cortadisd::sandbox::vm;

const SECRET: &str = "BEGIN-FAKE-PRIVATE-KEY";

fn docker_ok() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        let up = Command::new("docker")
            .args(["info", "--format", "{{.ServerVersion}}"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !up {
            eprintln!("docker is not available: skipping the tier 2 tests");
            return false;
        }
        // Build the runner image once, instead of every test's helper.
        let tag = vm::image_tag();
        let have = Command::new("docker")
            .args(["image", "inspect", &tag])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !have {
            let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("runner-image");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("Dockerfile"), vm::DOCKERFILE).unwrap();
            std::fs::write(dir.join("bridge.js"), vm::BRIDGE_JS).unwrap();
            std::fs::write(dir.join("init.sh"), vm::INIT_SH).unwrap();
            let st = Command::new("docker")
                .args(["build", "-q", "-t", &tag])
                .arg(&dir)
                .stdout(Stdio::null())
                .status()
                .unwrap();
            assert!(st.success(), "building the runner image failed");
        }
        true
    })
}

macro_rules! need_docker {
    () => {
        if !docker_ok() {
            return;
        }
    };
}

struct Env {
    d: TestDaemon,
    home: PathBuf,
}

fn daemon() -> Env {
    let h = Home::new();
    h.write("daemon.toml", &fake_config(""));
    let home = h.projects().join("fakehome");
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::write(home.join(".ssh/id_ed25519"), SECRET).unwrap();
    std::fs::write(home.join(".env"), SECRET).unwrap();
    let home = home.canonicalize().unwrap();
    // The fake HOME hides ~/.docker; keep the real Docker context (OrbStack,
    // Docker Desktop) by pointing DOCKER_CONFIG at it.
    let docker_config = std::env::var("DOCKER_CONFIG")
        .unwrap_or_else(|_| format!("{}/.docker", std::env::var("HOME").unwrap_or_default()));
    let d = TestDaemon::start_with(
        h,
        &[
            ("HOME", home.to_str().unwrap()),
            ("DOCKER_CONFIG", &docker_config),
        ],
    );
    Env { d, home }
}

fn vm_spec(name: &str, dir: String, network: Network) -> AgentSpec {
    let mut s = AgentSpec::new(name, "fake", dir);
    s.isolation = Isolation::Vm;
    s.vm_backend = VmBackend::Docker;
    s.network = network;
    s
}

fn create(c: &mut Client, s: AgentSpec) -> AgentInfo {
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap()
}

struct Out {
    text: String,
    code: Option<i32>,
    started: ExecStarted,
}

fn exec(c: &mut Client, name: &str, script: &str, tty: bool) -> Out {
    c.set_read_timeout(Some(std::time::Duration::from_secs(120)))
        .unwrap();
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

fn containers(label: &str) -> Vec<String> {
    let out = Command::new("docker")
        .args([
            "ps",
            "-a",
            "--filter",
            &format!("label=cortadis.agent={label}"),
            "--format",
            "{{.Names}}",
        ])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

fn confined(tty: bool) {
    need_docker!();
    let env = daemon();
    let mut c = env.d.client();
    let name = if tty { "vm-tty" } else { "vm-pipe" };
    let dir = env.d.project(name);
    create(&mut c, vm_spec(name, dir.clone(), Network::None));
    let outside = env.d.home.projects().join(format!("{name}-outside.txt"));
    let script = format!(
        "echo in > inside.txt && echo WROTE-INSIDE; \
         echo out > {outside} 2>/dev/null || echo NO-WRITE-OUTSIDE; \
         echo x > /etc/x 2>/dev/null || echo NO-ROOT-WRITE; \
         cat {home}/.ssh/id_ed25519 2>/dev/null || echo NO-SSH; \
         cat {home}/.env 2>/dev/null || echo NO-ENV; \
         ls {root} 2>/dev/null || echo NO-DAEMON-DIR; \
         test -S {sock} || echo NO-DAEMON-SOCKET; \
         echo h > $HOME/scratch && echo HOME-IS-WRITABLE; \
         test \"$(id -u)\" != 0 && echo NOT-ROOT; \
         git --version >/dev/null && echo HAS-GIT; \
         curl -sS -m 5 --noproxy '*' http://1.1.1.1/ >/dev/null 2>&1 || echo NO-NET",
        outside = outside.display(),
        home = env.home.display(),
        root = env.d.home.0.display(),
        sock = env.d.home.socket().display(),
    );
    let o = exec(&mut c, name, &script, tty);
    for want in [
        "WROTE-INSIDE",
        "NO-WRITE-OUTSIDE",
        "NO-ROOT-WRITE",
        "NO-SSH",
        "NO-ENV",
        "NO-DAEMON-DIR",
        "NO-DAEMON-SOCKET",
        "HOME-IS-WRITABLE",
        "NOT-ROOT",
        "HAS-GIT",
        "NO-NET",
    ] {
        assert!(o.text.contains(want), "missing {want} in {:?}", o.text);
    }
    assert_eq!(o.code, Some(0), "{:?}", o.text);
    assert!(!o.text.contains(SECRET), "{:?}", o.text);
    assert!(!outside.exists());
    // Written in the container, visible on the host at the same path.
    assert!(PathBuf::from(&dir).join("inside.txt").exists());
    assert!(!env.home.join("scratch").exists());
    let sb = o.started.sandbox.expect("sandbox info");
    assert_eq!(sb.isolation, Isolation::Vm);
    assert!(sb.backend.starts_with("docker"), "{}", sb.backend);
    assert!(
        sb.container
            .as_deref()
            .unwrap()
            .starts_with(&format!("cortadis-{name}-"))
    );
    assert!(sb.image.as_deref().unwrap().starts_with("cortadis-runner:"));
    // The last shell gone, the container goes too.
    wait_for(30, || containers(name).is_empty().then_some(()));
}

#[test]
fn vm_shell_is_confined() {
    confined(false);
}

#[test]
fn vm_interactive_shell_is_confined() {
    confined(true);
}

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
fn vm_network_goes_through_the_allowlist() {
    need_docker!();
    let env = daemon();
    let mut c = env.d.client();
    let port = test_server("HELLO-FROM-TEST-SERVER");
    let mut s = vm_spec("vm-net", env.d.project("vm-net"), Network::Allowlist);
    // The proxy runs on the host: its loopback is reachable on named ports only.
    s.network_allow = vec![format!("localhost:{port}")];
    create(&mut c, s);
    let script = format!(
        "curl -sS -m 20 http://localhost:{port}/ok; echo; \
         curl -sS -m 20 -o /dev/null -w 'BLOCKED-%{{http_code}}' http://not-allowed.test:{port}/; echo; \
         curl -sS -m 5 --noproxy '*' http://1.1.1.1/ >/dev/null 2>&1 || echo NO-DIRECT"
    );
    let o = exec(&mut c, "vm-net", &script, false);
    let sb = o.started.sandbox.clone().expect("sandbox info");
    assert!(sb.allow.contains(&format!("localhost:{port}")));
    assert!(o.text.contains("HELLO-FROM-TEST-SERVER"), "{:?}", o.text);
    assert!(o.text.contains("BLOCKED-403"), "{:?}", o.text);
    assert!(o.text.contains("NO-DIRECT"), "{:?}", o.text);
    // Container, proxy sidecar and network all go.
    wait_for(30, || containers("vm-net").is_empty().then_some(()));
}

/// The fake ACP agent is a host binary; it runs in the (Debian) container
/// only on Linux.
#[cfg(target_os = "linux")]
#[test]
fn vm_session_and_shell_share_a_container() {
    need_docker!();
    let env = daemon();
    let mut c = env.d.client();
    let mut s = vm_spec("vm-sess", env.d.project("vm-sess"), Network::None);
    s.mounts.push(Mount {
        path: fake_agent().to_string(),
        read_only: true,
    });
    create(&mut c, s);
    c.call::<AgentRun>(&RunParams {
        name: "vm-sess".into(),
        prompt: Some("hello-from-vm".into()),
        ..Default::default()
    })
    .unwrap();
    let logs = |c: &mut Client| {
        c.call::<AgentLogs>(&LogsParams {
            name: "vm-sess".into(),
            follow: false,
            tail: None,
        })
        .unwrap()
        .lines
    };
    wait_for(120, || {
        logs(&mut c)
            .iter()
            .any(|l| l.contains("ho: hello-from-vm"))
            .then_some(())
    });
    let info = c
        .call::<AgentGet>(&NameParams {
            name: "vm-sess".into(),
        })
        .unwrap();
    let sb = info.session.unwrap().sandbox.unwrap();
    assert_eq!(sb.isolation, Isolation::Vm);
    let o = exec(&mut c, "vm-sess", "echo IN-SESSION-CONTAINER", false);
    assert!(o.text.contains("IN-SESSION-CONTAINER"));
    assert_eq!(o.started.sandbox.unwrap().container, sb.container);
    c.call::<AgentStop>(&NameParams {
        name: "vm-sess".into(),
    })
    .unwrap();
    wait_for(30, || containers("vm-sess").is_empty().then_some(()));
}

/// Trust action `vm`: an org request starts the session at tier 2 even
/// though the agent's own isolation is process.
#[cfg(target_os = "linux")]
#[test]
fn trust_vm_runs_the_request_at_tier_2() {
    need_docker!();
    let env = daemon();
    let mut c = env.d.client();
    let mut s = AgentSpec::new("vm-trust", "fake", env.d.project("vm-trust"));
    s.vm_backend = VmBackend::Docker;
    s.network = Network::None;
    s.trust.org = TrustAction::Vm;
    s.mounts.push(Mount {
        path: fake_agent().to_string(),
        read_only: true,
    });
    create(&mut c, s);
    c.call::<AgentPrompt>(&PromptParams {
        name: "vm-trust".into(),
        text: "from-org".into(),
        origin: Some(Origin::Org),
        requested_by: Some("@member".into()),
        ..Default::default()
    })
    .unwrap();
    let info = c
        .call::<AgentGet>(&NameParams {
            name: "vm-trust".into(),
        })
        .unwrap();
    assert_eq!(info.spec.isolation, Isolation::Process);
    let sb = info.session.unwrap().sandbox.unwrap();
    assert_eq!(sb.isolation, Isolation::Vm);
    assert!(sb.backend.starts_with("docker"));
    c.call::<AgentStop>(&NameParams {
        name: "vm-trust".into(),
    })
    .unwrap();
    wait_for(30, || containers("vm-trust").is_empty().then_some(()));
}
