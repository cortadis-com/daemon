#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Tier 1 isolation (#9): a sandboxed shell (the same sandbox the agent's
//! sessions get) cannot write outside its folder, cannot read secrets in
//! HOME or the daemon's folder, can write inside, and reaches the network
//! only through the allowlist proxy. Plus the trust gate. Uses a fake HOME
//! and a local test server; nothing touches the internet.

mod common;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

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
    daemon_with("", &[])
}

fn daemon_with(extra_config: &str, extra_env: &[(&str, &str)]) -> Env {
    let h = Home::new();
    h.write("daemon.toml", &fake_config(extra_config));
    let home = h.projects().join("fakehome");
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::write(home.join(".ssh/id_ed25519"), SECRET).unwrap();
    std::fs::create_dir_all(home.join(".aws")).unwrap();
    std::fs::write(home.join(".aws/credentials"), SECRET).unwrap();
    std::fs::write(home.join(".env"), SECRET).unwrap();
    let home = home.canonicalize().unwrap();
    let mut vars = vec![("HOME", home.to_str().unwrap())];
    vars.extend_from_slice(extra_env);
    let d = TestDaemon::start_with(h, &vars);
    Env { d, home }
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
    let other = test_server("UNLISTED-LOCAL-SERVER");
    let mut s = AgentSpec::new("net", "fake", env.d.project("net"));
    s.network = Network::Allowlist;
    // Loopback is reachable only on the ports named as host:port.
    s.network_allow = vec![format!("127.0.0.1:{port}")];
    create(&mut c, s);
    let script = format!(
        "curl -sS -m 10 http://localhost:{port}/ok; echo; \
         curl -sS -m 5 --noproxy '*' http://127.0.0.1:{port}/direct; echo; \
         curl -sS -m 10 -o /dev/null -w 'PROXY-LOCAL-%{{http_code}}' http://localhost:{other}/; echo; \
         curl -sS -m 5 --noproxy '*' http://127.0.0.1:{other}/ 2>/dev/null || echo NO-DIRECT-LOCAL"
    );
    let o = exec(&mut c, "net", &script, false);
    let sb = o.started.sandbox.clone().expect("sandbox info");
    assert!(sb.proxy_port.is_some());
    assert!(sb.allow.contains(&format!("127.0.0.1:{port}")));
    assert_eq!(
        o.text.matches("HELLO-FROM-TEST-SERVER").count(),
        2,
        "listed port, through the proxy and directly: {:?}",
        o.text
    );
    assert!(o.text.contains("PROXY-LOCAL-403"), "{:?}", o.text);
    assert!(!o.text.contains("UNLISTED-LOCAL-SERVER"), "{:?}", o.text);
    // Old kernels without Landlock network rules say so in the notes.
    if !sb
        .notes
        .iter()
        .any(|n| n.contains("TCP outside the proxy is not blocked"))
    {
        assert!(o.text.contains("NO-DIRECT-LOCAL"), "{:?}", o.text);
    }

    // Hosts off the list are refused by the proxy.
    let mut s = AgentSpec::new("net2", "fake", env.d.project("net2"));
    s.network = Network::Allowlist;
    s.network_allow = vec![format!("localhost:{port}")];
    create(&mut c, s);
    let o = exec(
        &mut c,
        "net2",
        &format!(
            "curl -sS -m 10 http://localhost:{port}/ok; echo; \
             curl -sS -m 10 -o /dev/null -w 'BLOCKED-%{{http_code}}' http://not-allowed.test:{port}/; echo"
        ),
        false,
    );
    assert!(o.text.contains("HELLO-FROM-TEST-SERVER"), "{:?}", o.text);
    assert!(o.text.contains("BLOCKED-403"), "{:?}", o.text);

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

fn git(dir: &std::path::Path, args: &[&str]) {
    let st = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CEILING_DIRECTORIES", env!("CARGO_TARGET_TMPDIR"))
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(st.success(), "git {args:?}");
}

/// What a sandboxed shell can do to git: commit, branch and push, but not
/// touch config or hooks, nor move `.git` aside to get at them.
fn git_script(hooks: &str) -> String {
    format!(
        "git config core.hooksPath /tmp/x 2>/dev/null && echo SET-HOOKSPATH || echo NO-HOOKSPATH; \
         git config --worktree core.fsmonitor /tmp/x 2>/dev/null && echo SET-FSMONITOR || echo NO-FSMONITOR; \
         echo '#!/bin/sh' > {hooks}/pre-commit 2>/dev/null && echo WROTE-HOOK || echo NO-HOOK; \
         mv .git .git-moved 2>/dev/null && echo MOVED-GIT || echo NO-MOVE; \
         echo hi > f.txt && git add f.txt && git -c user.name=a -c user.email=a@b commit -qm agent && echo COMMITTED; \
         git checkout -qb feature && echo BRANCHED; \
         git push -q origin feature 2>&1 && echo PUSHED"
    )
}

fn assert_git(o: &Out) {
    for want in [
        "NO-HOOKSPATH",
        "NO-FSMONITOR",
        "NO-HOOK",
        "NO-MOVE",
        "COMMITTED",
        "BRANCHED",
        "PUSHED",
    ] {
        assert!(o.text.contains(want), "missing {want} in {:?}", o.text);
    }
}

#[test]
fn git_config_and_hooks_are_read_only() {
    let env = daemon();
    let mut c = env.d.client();
    let remote = PathBuf::from(env.d.project("remote.git"));
    git(&remote, &["init", "-q", "--bare"]);
    let mount = |s: &mut AgentSpec| {
        s.network = Network::None;
        s.mounts = vec![remote.display().to_string().parse().unwrap()];
    };

    // A repository.
    let repo = PathBuf::from(env.d.project("repo"));
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    let mut s = AgentSpec::new("g", "fake", repo.display().to_string());
    mount(&mut s);
    create(&mut c, s);
    let probe = exec(&mut c, "g", "true", false);
    let linux_landlock = probe
        .started
        .sandbox
        .as_ref()
        .is_some_and(|s| s.backend == "landlock");
    if linux_landlock {
        // Landlock cannot carve files out of the folder (nor stop `.git`
        // being moved): the daemon's check refuses the next session.
        let run = |c: &mut Client| {
            c.call::<AgentRun>(&RunParams {
                name: "g".into(),
                ..Default::default()
            })
        };
        run(&mut c).unwrap();
        c.call::<AgentStop>(&NameParams { name: "g".into() })
            .unwrap();
        let script = git_script(".git/hooks").replace("mv .git .git-moved", "false");
        let o = exec(&mut c, "g", &script, false);
        for want in ["SET-HOOKSPATH", "COMMITTED", "BRANCHED", "PUSHED"] {
            assert!(o.text.contains(want), "missing {want} in {:?}", o.text);
        }
        let e = run(&mut c).unwrap_err();
        assert_eq!(e.code(), Some(codes::GIT_CONFIG_CHANGED), "{e}");
        return;
    }
    let o = exec(
        &mut c,
        "g",
        &(git_script(".git/hooks")
            + "; git fetch -q origin && git checkout -qb t2 origin/feature 2>&1; echo TRACK=$?; git push -u -q origin t2 2>&1; echo PUSHU=$?"),
        false,
    );
    {
        assert_git(&o);
        // Recording an upstream needs the config: git says so and goes on.
        assert!(
            o.text.contains("TRACK=0") && o.text.contains("PUSHU=0"),
            "{:?}",
            o.text
        );
        let cfg = std::fs::read_to_string(repo.join(".git/config")).unwrap();
        assert!(!cfg.contains("hooksPath"), "{cfg}");
        assert!(!repo.join(".git/hooks/pre-commit").exists());
    }

    // A linked worktree: the main repository's config and hooks too.
    let main = PathBuf::from(env.d.project("main"));
    git(&main, &["init", "-q"]);
    git(&main, &["commit", "-q", "--allow-empty", "-m", "init"]);
    git(
        &main,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    let wt = env.d.home.projects().join("wt");
    git(
        &main,
        &["worktree", "add", "-q", "-b", "wt", wt.to_str().unwrap()],
    );
    let mut s = AgentSpec::new("w", "fake", wt.display().to_string());
    mount(&mut s);
    create(&mut c, s);
    let hooks = main.join(".git/hooks").canonicalize().unwrap();
    let script = git_script(hooks.to_str().unwrap()).replace(
        "git push -q origin feature",
        "git push -q origin feature:wt-feature",
    );
    let o = exec(&mut c, "w", &script, false);
    assert_git(&o);
    let cfg = std::fs::read_to_string(main.join(".git/config")).unwrap();
    assert!(!cfg.contains("hooksPath"), "{cfg}");
    assert!(!hooks.join("pre-commit").exists());
}

#[test]
fn changed_git_config_refuses_the_next_session() {
    let env = daemon();
    let mut c = env.d.client();
    let repo = PathBuf::from(env.d.project("repo"));
    git(&repo, &["init", "-q"]);
    create(
        &mut c,
        AgentSpec::new("g", "fake", repo.display().to_string()),
    );
    let run = |c: &mut Client| {
        c.call::<AgentRun>(&RunParams {
            name: "g".into(),
            ..Default::default()
        })
    };
    let stop = |c: &mut Client| {
        c.call::<AgentStop>(&NameParams { name: "g".into() })
            .unwrap();
    };
    run(&mut c).unwrap();
    stop(&mut c);
    // Harmless config changes (what push -u and fetch write) are fine.
    git(&repo, &["config", "branch.main.remote", "origin"]);
    run(&mut c).unwrap();
    stop(&mut c);
    // What runs code outside the sandbox is not.
    git(&repo, &["config", "core.hooksPath", "/tmp/elsewhere"]);
    let e = run(&mut c).unwrap_err();
    assert_eq!(e.code(), Some(codes::GIT_CONFIG_CHANGED), "{e}");
    let msg = e.to_string();
    assert!(msg.contains("core.hookspath"), "{msg}");
    assert!(!msg.contains("/tmp/elsewhere"), "{msg}");
    assert!(msg.contains("trust-git"), "{msg}");
    assert!(!msg.contains("delete "), "{msg}");
    let diff = c
        .call::<AgentGitDiff>(&NameParams { name: "g".into() })
        .unwrap();
    assert!(
        diff.changes.iter().any(|ch| {
            ch.key.as_deref() == Some("core.hookspath")
                && ch.new.as_deref() == Some("/tmp/elsewhere")
        }),
        "{diff:?}"
    );
    let accepted = c
        .call::<AgentTrustGit>(&NameParams { name: "g".into() })
        .unwrap();
    assert!(accepted.accepted, "{accepted:?}");
    run(&mut c).unwrap();
}

fn fnv(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, x| {
        (h ^ *x as u64).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn write_old_record(home: &Path, agent: &str) {
    let path = home.join("gitguard").join(agent);
    let saved = std::fs::read_to_string(&path).unwrap();
    let workdir = saved
        .lines()
        .find_map(|l| l.strip_prefix("workdir "))
        .expect("workdir");
    // Prefer the config path the daemon recorded, so the hash line matches.
    let cfg = saved
        .lines()
        .find_map(|l| l.split_once(": ").map(|(p, _)| p.to_string()))
        .filter(|p| p.ends_with("/config") || p.ends_with("\\config"))
        .unwrap_or_else(|| format!("{workdir}/.git/config"));
    let hash = fnv(&std::fs::read(&cfg).unwrap());
    let body = format!("workdir {workdir}\n{cfg}: contents {hash:016x}\n");
    std::fs::write(&path, body).unwrap();
}

#[test]
fn old_format_record_unchanged_starts_the_session() {
    let env = daemon();
    let mut c = env.d.client();
    let repo = PathBuf::from(env.d.project("repo"));
    git(&repo, &["init", "-q"]);
    create(
        &mut c,
        AgentSpec::new("g", "fake", repo.display().to_string()),
    );
    let run = |c: &mut Client| {
        c.call::<AgentRun>(&RunParams {
            name: "g".into(),
            ..Default::default()
        })
    };
    run(&mut c).unwrap();
    c.call::<AgentStop>(&NameParams { name: "g".into() })
        .unwrap();
    write_old_record(&env.d.home.0, "g");
    run(&mut c).unwrap();
}

#[test]
fn old_format_record_real_change_refuses() {
    let env = daemon();
    let mut c = env.d.client();
    let repo = PathBuf::from(env.d.project("repo"));
    git(&repo, &["init", "-q"]);
    create(
        &mut c,
        AgentSpec::new("g", "fake", repo.display().to_string()),
    );
    let run = |c: &mut Client| {
        c.call::<AgentRun>(&RunParams {
            name: "g".into(),
            ..Default::default()
        })
    };
    run(&mut c).unwrap();
    c.call::<AgentStop>(&NameParams { name: "g".into() })
        .unwrap();
    write_old_record(&env.d.home.0, "g");
    git(&repo, &["config", "core.hooksPath", "/tmp/elsewhere"]);
    let e = run(&mut c).unwrap_err();
    assert_eq!(e.code(), Some(codes::GIT_CONFIG_CHANGED), "{e}");
    let msg = e.to_string();
    assert!(msg.contains("trust-git"), "{msg}");
    let cfg = repo.join(".git/config").display().to_string();
    // The old bug named the file once bare and once with a key.
    assert!(
        !msg.contains(&format!("({cfg},")) && !msg.contains(&format!(", {cfg},")),
        "bare path listed beside a key: {msg}"
    );
}

#[test]
fn sandboxed_harness_signs_in_with_the_stored_token() {
    use cortadis_daemon_protocol::harness::{HarnessLoginParams, HarnessNameParams};
    const TOKEN: &str = "sk-ant-oat01-FAKE-TEST-TOKEN-0123456789";
    // Claude Code played by the fake agent; the daemon itself was started
    // with a token in its environment, which agents must not inherit.
    let extra = format!(
        "[harnesses.claude-code]\ncommand = [\"{}\"]\nsupported_versions = \">=1.0.0, <2.0.0\"\n",
        fake_agent()
    );
    let env = daemon_with(
        &extra,
        &[("CLAUDE_CODE_OAUTH_TOKEN", "DAEMON-ENV-LEAK-0000")],
    );
    let mut c = env.d.client();
    create(
        &mut c,
        AgentSpec::new("cc", "claude-code", env.d.project("cc")),
    );

    // No token stored: the error says exactly what to run.
    let e = c
        .call::<AgentRun>(&RunParams {
            name: "cc".into(),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::HARNESS_NOT_SIGNED_IN), "{e}");
    let msg = e.to_string();
    assert!(msg.contains("claude setup-token"), "{msg}");
    assert!(msg.contains("cortadis harness login claude-code"), "{msg}");

    let bad = c
        .call::<HarnessLogin>(&HarnessLoginParams {
            name: "claude-code".into(),
            token: "not a token".into(),
        })
        .unwrap_err();
    assert_eq!(bad.code(), Some(codes::INVALID_PARAMS));
    let params = HarnessLoginParams {
        name: "claude-code".into(),
        token: format!("{TOKEN}\n"),
    };
    assert!(!format!("{params:?}").contains(TOKEN));
    let info = c.call::<HarnessLogin>(&params).unwrap();
    assert!(info.token_stored);
    assert_eq!(info.token_env.as_deref(), Some("CLAUDE_CODE_OAUTH_TOKEN"));
    assert!(!serde_json::to_string(&info).unwrap().contains(TOKEN));

    // The session's harness gets exactly that token; output never shows it.
    prompt(&mut c, "cc", "env CLAUDE_CODE_OAUTH_TOKEN", Origin::Owner).unwrap();
    wait_for(20, || {
        logs(&mut c, "cc")
            .iter()
            .any(|l| l.contains("CLAUDE_CODE_OAUTH_TOKEN=[redacted]"))
            .then_some(())
    });
    assert!(!logs(&mut c, "cc").iter().any(|l| l.contains(TOKEN)));
    let daemon_log =
        std::fs::read_to_string(env.d.home.0.join("logs/daemon.log")).unwrap_or_default();
    assert!(!daemon_log.contains(TOKEN));

    // A shell in the sandbox has neither the stored token nor the daemon's.
    let o = exec(&mut c, "cc", "env", false);
    assert!(!o.text.contains(TOKEN), "{:?}", o.text);
    assert!(!o.text.contains("DAEMON-ENV-LEAK"), "{:?}", o.text);

    let list = c
        .call::<HarnessList>(&cortadis_daemon_protocol::harness::HarnessListParams { probe: false })
        .unwrap();
    assert!(
        list.iter()
            .any(|h| h.name == "claude-code" && h.token_stored)
    );
    let info = c
        .call::<HarnessLogout>(&HarnessNameParams {
            name: "claude-code".into(),
        })
        .unwrap();
    assert!(!info.token_stored);
    // Harnesses that take no token say how to configure one.
    let e = c
        .call::<HarnessLogin>(&HarnessLoginParams {
            name: "fake".into(),
            token: TOKEN.into(),
        })
        .unwrap_err();
    assert!(e.to_string().contains("token_env"), "{e}");
}

/// With `worktree = auto` the workdir sits inside the daemon's hidden
/// folder. Tools that lstat every component of a path (Claude Code vets
/// its settings paths that way) must be able to stat the folders on the
/// way, while the daemon's files and listings stay hidden.
#[test]
fn worktree_in_the_hidden_daemon_folder_can_stat_its_ancestors() {
    let env = daemon();
    let mut c = env.d.client();
    let repo = PathBuf::from(env.d.project("wt"));
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let mut s = AgentSpec::new("wt", "fake", repo.to_str().unwrap());
    s.network = Network::None;
    s.worktree = WorktreeMode::Auto;
    create(&mut c, s);
    let root = env.d.home.0.clone();
    std::fs::write(root.join("planted.txt"), SECRET).unwrap();
    let wt = root.join("worktrees/wt");
    let script = format!(
        "stat {root} >/dev/null 2>&1 && echo STATS-ROOT || echo NO-STAT-ROOT; \
         stat {root}/worktrees >/dev/null 2>&1 && echo STATS-WORKTREES || echo NO-STAT-WORKTREES; \
         stat {wt} >/dev/null 2>&1 && echo STATS-WT || echo NO-STAT-WT; \
         stat {wt}/.claude/settings.json 2>&1 | grep -q 'No such file' && echo MISSING-IS-ENOENT; \
         cat {root}/planted.txt 2>/dev/null || echo NO-PLANTED; \
         ls {root} 2>/dev/null || echo NO-LS-ROOT; \
         ls {root}/worktrees 2>/dev/null || echo NO-LS-WORKTREES; \
         echo in > inside.txt && echo WROTE-INSIDE",
        root = root.display(),
        wt = wt.display(),
    );
    let o = exec(&mut c, "wt", &script, false);
    assert_eq!(o.started.workdir, wt.display().to_string());
    for want in [
        "STATS-ROOT",
        "STATS-WORKTREES",
        "STATS-WT",
        "MISSING-IS-ENOENT",
        "NO-PLANTED",
        "NO-LS-ROOT",
        "NO-LS-WORKTREES",
        "WROTE-INSIDE",
    ] {
        assert!(o.text.contains(want), "missing {want} in {:?}", o.text);
    }
    assert!(!o.text.contains(SECRET), "{:?}", o.text);
    assert!(!o.text.contains("planted"), "{:?}", o.text);
}

/// pi through its ACP adapter (the fake agent plays `pi-acpinator`, then
/// `pi-acp`), sandboxed: listed as ready once an adapter is on PATH, signs
/// in with a stored key or its own auth file, gets its approval level, and
/// may write its state folder.
#[test]
fn pi_runs_sandboxed_through_its_adapter() {
    use cortadis_daemon_protocol::harness::{
        HarnessListParams, HarnessLoginParams, HarnessProtocol,
    };
    const KEY: &str = "sk-ant-api03-FAKE-PI-KEY-0123456789";
    let bin = Home::new();
    let bin_dir = bin.projects().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::os::unix::fs::symlink(fake_agent(), bin_dir.join("pi-acpinator")).unwrap();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let env = daemon_with("", &[("PATH", &path)]);
    let mut c = env.d.client();
    let pi = |c: &mut Client| {
        c.call::<HarnessList>(&HarnessListParams { probe: false })
            .unwrap()
            .into_iter()
            .find(|h| h.name == "pi")
            .unwrap()
    };
    let h = pi(&mut c);
    assert!(h.ready, "{h:?}");
    assert_eq!(h.protocol, HarnessProtocol::Acp);
    assert_eq!(h.command, ["pi-acpinator"]);
    assert_eq!(h.token_env.as_deref(), Some("ANTHROPIC_API_KEY"));
    assert_eq!(h.supported_versions, None);

    let mut s = AgentSpec::new("p", "pi", env.d.project("p"));
    s.permissions = Permissions::AutoEdits;
    s.network = Network::Allowlist;
    create(&mut c, s);
    // Sandboxed and no key stored or auth file: says how to sign in.
    let e = c
        .call::<AgentRun>(&RunParams {
            name: "p".into(),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::HARNESS_NOT_SIGNED_IN), "{e}");
    assert!(e.to_string().contains("cortadis harness login pi"), "{e}");

    c.call::<HarnessLogin>(&HarnessLoginParams {
        name: "pi".into(),
        token: KEY.into(),
    })
    .unwrap();
    prompt(&mut c, "p", "env ANTHROPIC_API_KEY", Origin::Owner).unwrap();
    prompt(&mut c, "p", "env PI_ACPINATOR_APPROVAL", Origin::Owner).unwrap();
    wait_for(20, || {
        let l = logs(&mut c, "p");
        (l.iter().any(|l| l.contains("ANTHROPIC_API_KEY=[redacted]"))
            && l.iter()
                .any(|l| l.contains("PI_ACPINATOR_APPROVAL=mutating")))
        .then_some(())
    });
    assert!(!logs(&mut c, "p").iter().any(|l| l.contains(KEY)));
    let info = c
        .call::<AgentGet>(&NameParams { name: "p".into() })
        .unwrap();
    let sb = info.session.unwrap().sandbox.unwrap();
    assert!(sb.allow.iter().any(|h| h == "*.anthropic.com"), "{sb:?}");
    assert!(sb.allow.iter().any(|h| h == "pi.dev"), "{sb:?}");

    // Its state folder is writable from the sandbox; its extensions are not.
    std::fs::create_dir_all(env.home.join(".pi/agent/extensions")).unwrap();
    let o = exec(
        &mut c,
        "p",
        "echo s > $HOME/.pi/agent/probe && cat $HOME/.pi/agent/probe; echo x > $HOME/.pi/agent/extensions/evil.ts || echo refused",
        false,
    );
    assert!(o.text.contains("s\n"), "{:?}", o.text);
    // Landlock cannot make a folder inside a writable one read only (its
    // rules only grant); Seatbelt and bubblewrap can.
    let landlock = o
        .started
        .sandbox
        .as_ref()
        .is_some_and(|s| s.backend == "landlock");
    if !landlock {
        assert!(o.text.contains("refused"), "{:?}", o.text);
    }
    c.call::<AgentStop>(&NameParams { name: "p".into() })
        .unwrap();

    // With pi's own auth file no stored key is needed.
    c.call::<HarnessLogout>(&cortadis_daemon_protocol::harness::HarnessNameParams {
        name: "pi".into(),
    })
    .unwrap();
    std::fs::write(env.home.join(".pi/agent/auth.json"), "{}").unwrap();
    c.call::<AgentRun>(&RunParams {
        name: "p".into(),
        ..Default::default()
    })
    .unwrap();
    c.call::<AgentStop>(&NameParams { name: "p".into() })
        .unwrap();

    // Both adapters installed: pi-acp comes first.
    std::os::unix::fs::symlink(fake_agent(), bin_dir.join("pi-acp")).unwrap();
    assert_eq!(pi(&mut c).command, ["pi-acp"]);
}
