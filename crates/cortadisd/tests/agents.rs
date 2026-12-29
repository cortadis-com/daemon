#![cfg(unix)]
mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

use common::*;
use cortadis_daemon_protocol::agent::*;
use cortadis_daemon_protocol::base64;
use cortadis_daemon_protocol::client::{Client, ClientError};
use cortadis_daemon_protocol::events::{Event, EventNotification, SubscribeParams, Topic};
use cortadis_daemon_protocol::exec::*;
use cortadis_daemon_protocol::methods::*;
use cortadis_daemon_protocol::rpc::codes;

fn spec(d: &TestDaemon, name: &str) -> AgentSpec {
    AgentSpec::new(name, "fake", d.project(name))
}

fn create(c: &mut Client, s: AgentSpec) -> AgentInfo {
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap()
}

fn get(c: &mut Client, name: &str) -> Result<AgentInfo, ClientError> {
    c.call::<AgentGet>(&NameParams { name: name.into() })
}

fn run(c: &mut Client, name: &str) -> Result<AgentInfo, ClientError> {
    c.call::<AgentRun>(&RunParams {
        name: name.into(),
        ..Default::default()
    })
}

fn stop(c: &mut Client, name: &str) -> AgentInfo {
    c.call::<AgentStop>(&NameParams { name: name.into() })
        .unwrap()
}

fn prompt(c: &mut Client, name: &str, text: &str) -> AgentInfo {
    c.call::<AgentPrompt>(&PromptParams {
        name: name.into(),
        text: text.into(),
        ..Default::default()
    })
    .unwrap()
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

fn wait_log(c: &mut Client, name: &str, needle: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let lines = logs(c, name);
        if lines.iter().any(|l| l.contains(needle)) {
            return;
        }
        if std::time::Instant::now() > deadline {
            panic!("{needle:?} not in log: {lines:#?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

fn wait_state(c: &mut Client, name: &str, f: impl Fn(&AgentInfo) -> bool) -> AgentInfo {
    wait_for(10, || get(c, name).ok().filter(|i| f(i)))
}

fn spec_error(e: ClientError) -> SpecError {
    match e {
        ClientError::Rpc(r) => {
            assert_eq!(r.code, codes::INVALID_SPEC, "{}", r.message);
            serde_json::from_value(r.data.unwrap()).unwrap()
        }
        other => panic!("{other}"),
    }
}

#[test]
fn create_get_list_rm() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let info = create(&mut c, spec(&d, "a"));
    assert_eq!(info.state, AgentState::Created);
    assert_eq!(get(&mut c, "a").unwrap().spec, info.spec);
    assert!(
        c.call::<AgentList>(&ListParams { all: false })
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        c.call::<AgentList>(&ListParams { all: true })
            .unwrap()
            .len(),
        1
    );
    let e = c
        .call::<AgentCreate>(&CreateParams {
            spec: spec(&d, "a"),
            move_here: false,
        })
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::ALREADY_EXISTS));

    let file = d.home.0.join("agents/a.toml");
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let on_disk: AgentSpec = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(on_disk, info.spec);

    c.call::<AgentRm>(&RmParams {
        name: "a".into(),
        retire: false,
    })
    .unwrap();
    assert_eq!(get(&mut c, "a").unwrap_err().code(), Some(codes::NOT_FOUND));
    assert!(!file.exists());
}

#[test]
fn specs_survive_daemon_restart() {
    let d = TestDaemon::with_fake("");
    let mut s = spec(&d, "a");
    s.rooms = vec!["#x".into()];
    s.env.insert("FOO".into(), "bar".into());
    create(&mut d.client(), s.clone());
    let d = d.restart_daemon();
    assert_eq!(get(&mut d.client(), "a").unwrap().spec, s);
}

fn invalid_cases(d: &TestDaemon) -> Vec<(AgentPatch, &'static str)> {
    let p = |f: &dyn Fn(&mut AgentPatch)| {
        let mut p = AgentPatch::default();
        f(&mut p);
        p
    };
    let missing = d.home.0.join("nope").display().to_string();
    vec![
        (p(&|p| p.harness = Some("nosuch".into())), "harness"),
        (p(&|p| p.harness = Some("Bad".into())), "harness"),
        (p(&|p| p.dir = Some("relative".into())), "dir"),
        (p(&|p| p.dir = Some(missing.clone())), "dir"),
        (p(&|p| p.rooms = Some(vec!["a b".into()])), "rooms"),
        (
            p(&|p| p.env = Some(BTreeMap::from([("CORTADIS_X".into(), "1".into())]))),
            "env",
        ),
        (
            p(&|p| {
                p.mounts = Some(vec![Mount {
                    path: missing.clone(),
                    read_only: false,
                }])
            }),
            "mounts",
        ),
        (p(&|p| p.limits.cpus = Some(-2.0)), "limits.cpus"),
    ]
}

#[test]
fn create_and_update_share_validation() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let base = spec(&d, "a");
    create(&mut c, base.clone());
    let e = spec_error(
        c.call::<AgentCreate>(&CreateParams {
            spec: AgentSpec::new("Bad Name", "fake", base.dir.clone()),
            move_here: false,
        })
        .unwrap_err(),
    );
    assert_eq!(e.field, "name");
    for (patch, field) in invalid_cases(&d) {
        let mut bad = base.apply(&patch);
        bad.name = "b".into();
        let from_create = spec_error(
            c.call::<AgentCreate>(&CreateParams {
                spec: bad,
                move_here: false,
            })
            .unwrap_err(),
        );
        let from_update = spec_error(
            c.call::<AgentUpdate>(&UpdateParams {
                name: "a".into(),
                patch,
            })
            .unwrap_err(),
        );
        assert_eq!(from_create.field, field);
        assert_eq!(from_update, from_create);
    }
    // Nothing changed.
    assert_eq!(get(&mut c, "a").unwrap().spec, base);
}

#[test]
fn update_changes_every_field() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let base = spec(&d, "a");
    create(&mut c, base.clone());
    let target = AgentSpec {
        name: "renamed".into(),
        harness: "codex".into(),
        dir: d.project("other"),
        rooms: vec!["#b".into(), "#c".into()],
        listen: Listen::Mentions,
        worktree: WorktreeMode::Auto,
        isolation: Isolation::Vm,
        vm_backend: VmBackend::Docker,
        network: Network::Full,
        network_allow: vec!["example.com".into()],
        restart: RestartPolicy::UnlessStopped,
        idle_timeout_secs: 5,
        permissions: Permissions::AutoEdits,
        transcript_keep_days: 7,
        transcript_max_mb: 50,
        sync: SyncMode::On,
        secret_env: vec!["X".into()],
        env: BTreeMap::from([("X".into(), "1".into())]),
        mounts: vec![Mount {
            path: d.project("m"),
            read_only: true,
        }],
        limits: Limits {
            cpus: 1.5,
            memory_mb: 512,
            wall_time_secs: 60,
        },
        trust: TrustPolicy {
            owner: TrustAction::Vm,
            org: TrustAction::Approval,
            outside: TrustAction::Deny,
        },
        decisions: DecisionPolicy {
            timeout_secs: 30,
            on_timeout: OnTimeout::Recommended,
        },
    };
    let mut patch = AgentPatch::default();
    for fi in FIELDS {
        assert_ne!(base.field(fi.path), target.field(fi.path), "{}", fi.path);
        patch.set(fi.path, target.field(fi.path).unwrap()).unwrap();
    }
    let info = c
        .call::<AgentUpdate>(&UpdateParams {
            name: "a".into(),
            patch,
        })
        .unwrap();
    assert_eq!(info.spec, target);
    assert_eq!(get(&mut c, "renamed").unwrap().spec, target);
    assert_eq!(get(&mut c, "a").unwrap_err().code(), Some(codes::NOT_FOUND));
    assert!(d.home.0.join("agents/renamed.toml").exists());
    assert!(!d.home.0.join("agents/a.toml").exists());

    // One field at a time works too.
    for fi in FIELDS.iter().filter(|f| f.path != "name") {
        let mut p = AgentPatch::default();
        p.set(fi.path, base.field(fi.path).unwrap()).unwrap();
        let info = c
            .call::<AgentUpdate>(&UpdateParams {
                name: "renamed".into(),
                patch: p,
            })
            .unwrap();
        assert_eq!(info.spec.field(fi.path), base.field(fi.path), "{}", fi.path);
    }
}

#[test]
fn run_prompt_logs_stop() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut ev = d.client();
    ev.call::<Subscribe>(&SubscribeParams {
        topics: vec![Topic::Session],
        agent: Some("a".into()),
    })
    .unwrap();
    let mut s = spec(&d, "a");
    s.env.insert("FOO".into(), "bar".into());
    create(&mut c, s);
    let info = c
        .call::<AgentRun>(&RunParams {
            name: "a".into(),
            prompt: Some("hello".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(info.state, AgentState::Running);
    let session = info.session.unwrap();
    assert!(session.pid > 0);
    wait_log(&mut c, "a", "echo: hello");
    prompt(&mut c, "a", "env");
    wait_log(&mut c, "a", "FOO=bar");
    let lines = logs(&mut c, "a");
    assert!(lines.iter().any(|l| l.contains("agent=a")), "{lines:?}");
    assert!(
        lines.iter().any(|l| l.starts_with("client ")),
        "stderr captured: {lines:?}"
    );
    assert!(
        lines.iter().any(|l| l == "> hello"),
        "prompts logged: {lines:?}"
    );
    let tail = c
        .call::<AgentLogs>(&LogsParams {
            name: "a".into(),
            follow: false,
            tail: Some(1),
        })
        .unwrap();
    assert_eq!(tail.lines.len(), 1);

    // ps shows it.
    let ps = c.call::<AgentList>(&ListParams { all: false }).unwrap();
    assert_eq!(ps.len(), 1);

    let info = stop(&mut c, "a");
    assert_eq!(info.state, AgentState::Stopped);
    assert_eq!(info.last_exit.unwrap().reason, ExitReason::Stopped);
    assert!(info.session.is_none());

    // Events arrived without polling.
    let mut started = false;
    loop {
        let n = ev.next_notification().unwrap();
        let e: EventNotification = serde_json::from_value(n.params).unwrap();
        match e.event {
            Event::SessionStarted { session: s, .. } => {
                assert_eq!(s, session.id);
                started = true;
            }
            Event::SessionExited { exit, .. } => {
                assert_eq!(exit.reason, ExitReason::Stopped);
                break;
            }
            _ => {}
        }
    }
    assert!(started);
}

#[test]
fn logs_follow_streams() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    create(&mut c, spec(&d, "a"));
    run(&mut c, "a").unwrap();
    let mut f = d.client();
    let r = f
        .call::<AgentLogs>(&LogsParams {
            name: "a".into(),
            follow: true,
            tail: None,
        })
        .unwrap();
    let sub = r.subscription.unwrap();
    prompt(&mut c, "a", "ping");
    loop {
        let n = f.next_notification().unwrap();
        let e: EventNotification = serde_json::from_value(n.params).unwrap();
        assert_eq!(e.subscription, sub);
        if let Event::SessionOutput { line, .. } = e.event
            && line.contains("ping")
            && line.starts_with("echo:")
        {
            break;
        }
    }
}

#[test]
fn one_session_per_agent() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    create(&mut c, spec(&d, "a"));
    run(&mut c, "a").unwrap();
    assert_eq!(run(&mut c, "a").unwrap_err().code(), Some(codes::CONFLICT));
}

#[test]
fn run_rm_one_shot() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let info = c
        .call::<AgentRun>(&RunParams {
            name: "quick".into(),
            spec: Some(spec(&d, "quick")),
            rm: true,
            prompt: Some("exit".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(info.state, AgentState::Running);
    wait_for(10, || {
        get(&mut c, "quick")
            .err()
            .filter(|e| e.code() == Some(codes::NOT_FOUND))
    });
    assert!(!d.home.0.join("agents/quick.toml").exists());
}

#[test]
fn restart_on_failure() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut s = spec(&d, "a");
    s.restart = RestartPolicy::OnFailure;
    create(&mut c, s);
    let first = run(&mut c, "a").unwrap().session.unwrap().id;
    prompt(&mut c, "a", "crash");
    let info = wait_state(&mut c, "a", |i| {
        i.restarts == 1 && i.state == AgentState::Running
    });
    assert_ne!(info.session.unwrap().id, first);
    assert_eq!(info.last_exit.unwrap().reason, ExitReason::Crashed);
    // A clean exit is not a failure.
    prompt(&mut c, "a", "exit");
    let info = wait_state(&mut c, "a", |i| i.state == AgentState::Exited);
    assert_eq!(info.last_exit.unwrap().code, Some(0));
    assert_eq!(info.restarts, 1);

    // Policy "no": a crash stays down.
    let mut s = spec(&d, "b");
    s.restart = RestartPolicy::No;
    create(&mut c, s);
    run(&mut c, "b").unwrap();
    prompt(&mut c, "b", "crash");
    let info = wait_state(&mut c, "b", |i| i.state == AgentState::Exited);
    assert_eq!(info.last_exit.unwrap().code, Some(3));
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(get(&mut c, "b").unwrap().state, AgentState::Exited);
}

#[test]
fn unless_stopped_restarts_on_exit_and_boot() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    for (name, policy) in [
        ("keep", RestartPolicy::UnlessStopped),
        ("fail", RestartPolicy::OnFailure),
        ("once", RestartPolicy::No),
        ("stopped", RestartPolicy::UnlessStopped),
    ] {
        let mut s = spec(&d, name);
        s.restart = policy;
        create(&mut c, s);
        run(&mut c, name).unwrap();
    }
    // unless-stopped also comes back after a clean exit.
    prompt(&mut c, "keep", "exit");
    wait_state(&mut c, "keep", |i| {
        i.restarts == 1 && i.state == AgentState::Running
    });
    stop(&mut c, "stopped");
    drop(c);

    let d = d.restart_daemon();
    let mut c = d.client();
    wait_state(&mut c, "keep", |i| i.state == AgentState::Running);
    wait_state(&mut c, "fail", |i| i.state == AgentState::Running);
    let once = get(&mut c, "once").unwrap();
    assert_eq!(once.state, AgentState::Created);
    assert_eq!(get(&mut c, "stopped").unwrap().state, AgentState::Created);
}

#[test]
fn folder_held_and_worktree_auto() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let dir = d.project("shared");
    create(&mut c, AgentSpec::new("a", "fake", dir.clone()));
    create(&mut c, AgentSpec::new("b", "fake", dir.clone()));
    run(&mut c, "a").unwrap();
    let e = run(&mut c, "b").unwrap_err();
    assert_eq!(e.code(), Some(codes::CONFLICT));
    assert!(e.to_string().contains("held by running agent a"), "{e}");

    // A git repo: each agent gets its own worktree, so both run.
    let repo = d.project("repo");
    let git = |args: &[&str]| {
        let st = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C", &repo])
            .args(args)
            .output()
            .unwrap();
        assert!(
            st.status.success(),
            "{}",
            String::from_utf8_lossy(&st.stderr)
        );
        String::from_utf8_lossy(&st.stdout).into_owned()
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "init"]);
    for name in ["w1", "w2"] {
        let mut s = AgentSpec::new(name, "fake", repo.clone());
        s.worktree = WorktreeMode::Auto;
        create(&mut c, s);
    }
    let w1 = run(&mut c, "w1").unwrap().session.unwrap().workdir;
    let w2 = run(&mut c, "w2").unwrap().session.unwrap().workdir;
    assert_ne!(w1, w2);
    assert!(w1.ends_with("worktrees/w1"), "{w1}");
    let list = git(&["worktree", "list"]);
    assert!(
        list.contains("cortadis/w1") && list.contains("cortadis/w2"),
        "{list}"
    );
    wait_log(&mut c, "w1", &format!("ready in {w1}"));
    assert!(
        c.call::<AgentGet>(&NameParams { name: "w1".into() })
            .unwrap()
            .notes
            .is_empty()
    );

    // dir below the top of its repository: the worktree is of the whole
    // repository, which agent.get and the session log say.
    let sub = PathBuf::from(&repo).join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let mut s = AgentSpec::new("ws", "fake", sub.to_str().unwrap());
    s.worktree = WorktreeMode::Auto;
    let info = create(&mut c, s);
    assert!(
        info.notes
            .iter()
            .any(|n| n.contains("not the top of its git repository") && n.contains(&repo)),
        "{:?}",
        info.notes
    );
    let got = c
        .call::<AgentGet>(&NameParams { name: "ws".into() })
        .unwrap();
    assert_eq!(got.notes, info.notes);
    run(&mut c, "ws").unwrap();
    wait_log(&mut c, "ws", "warning: dir");

    // Not a repo: worktree auto is refused with a clear error.
    let mut s = AgentSpec::new("nr", "fake", d.project("plain"));
    s.worktree = WorktreeMode::Auto;
    create(&mut c, s);
    assert_eq!(spec_error(run(&mut c, "nr").unwrap_err()).field, "worktree");
}

#[test]
fn cap_refuses_or_queues() {
    let d = TestDaemon::with_fake("max_running = 1");
    let mut c = d.client();
    create(&mut c, spec(&d, "a"));
    create(&mut c, spec(&d, "b"));
    run(&mut c, "a").unwrap();
    let e = run(&mut c, "b").unwrap_err();
    assert_eq!(e.code(), Some(codes::AT_CAPACITY));
    assert!(e.to_string().contains("1 of 1"), "{e}");
    let info = c
        .call::<AgentRun>(&RunParams {
            name: "b".into(),
            queue: true,
            prompt: Some("queued hello".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(info.state, AgentState::Queued);
    let st = c.call::<DaemonStatus>(&()).unwrap();
    assert_eq!(
        (st.agents_running, st.agents_queued, st.max_running),
        (1, 1, 1)
    );
    stop(&mut c, "a");
    wait_state(&mut c, "b", |i| i.state == AgentState::Running);
    wait_log(&mut c, "b", "queued hello");
}

#[test]
fn idle_timeout_exits_without_restart() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut s = spec(&d, "a");
    s.idle_timeout_secs = 1;
    s.restart = RestartPolicy::UnlessStopped;
    create(&mut c, s);
    run(&mut c, "a").unwrap();
    let info = wait_state(&mut c, "a", |i| i.state == AgentState::Stopped);
    assert_eq!(info.last_exit.unwrap().reason, ExitReason::IdleTimeout);
    assert_eq!(info.restarts, 0);
    // Work starts it again.
    let info = prompt(&mut c, "a", "back");
    assert_eq!(info.state, AgentState::Running);
    wait_log(&mut c, "a", "echo: back");
}

#[test]
fn wall_time_limit_stops_session() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut s = spec(&d, "a");
    s.limits.wall_time_secs = 1;
    s.idle_timeout_secs = 0;
    create(&mut c, s);
    run(&mut c, "a").unwrap();
    let info = wait_state(&mut c, "a", |i| i.state == AgentState::Stopped);
    assert_eq!(info.last_exit.unwrap().reason, ExitReason::WallTime);
}

#[test]
fn restart_method_starts_new_session() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    create(&mut c, spec(&d, "a"));
    let first = run(&mut c, "a").unwrap().session.unwrap().id;
    let info = c
        .call::<AgentRestart>(&NameParams { name: "a".into() })
        .unwrap();
    assert_eq!(info.state, AgentState::Running);
    assert_ne!(info.session.unwrap().id, first);
}

#[test]
fn rm_stops_running_agent() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    create(&mut c, spec(&d, "a"));
    let pid = run(&mut c, "a").unwrap().session.unwrap().pid;
    c.call::<AgentRm>(&RmParams {
        name: "a".into(),
        retire: false,
    })
    .unwrap();
    assert_eq!(get(&mut c, "a").unwrap_err().code(), Some(codes::NOT_FOUND));
    // SAFETY: probing a pid with signal 0.
    assert_ne!(
        unsafe { libc::kill(pid as i32, 0) },
        0,
        "harness still alive"
    );
}

#[test]
fn join_leave_move() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    create(&mut c, spec(&d, "a"));
    let join = |c: &mut Client, room: &str| {
        c.call::<AgentJoin>(&RoomParams {
            name: "a".into(),
            room: room.into(),
        })
    };
    let leave = |c: &mut Client, room: &str| {
        c.call::<AgentLeave>(&RoomParams {
            name: "a".into(),
            room: room.into(),
        })
    };
    join(&mut c, "#x").unwrap();
    let info = join(&mut c, "#x").unwrap();
    assert_eq!(info.spec.rooms, vec!["#x".to_string()]);
    join(&mut c, "#y").unwrap();
    assert_eq!(
        spec_error(join(&mut c, "bad room").unwrap_err()).field,
        "rooms"
    );
    assert_eq!(
        leave(&mut c, "#x").unwrap().spec.rooms,
        vec!["#y".to_string()]
    );
    assert_eq!(
        leave(&mut c, "#x").unwrap_err().code(),
        Some(codes::NOT_FOUND)
    );

    let here = c.call::<DaemonStatus>(&()).unwrap().machine;
    let mv = |c: &mut Client, to: &str| {
        c.call::<AgentMove>(&MoveParams {
            name: "a".into(),
            to: to.into(),
        })
    };
    assert_eq!(mv(&mut c, "elsewhere").unwrap().machine, "elsewhere");
    let e = run(&mut c, "a").unwrap_err();
    assert_eq!(e.code(), Some(codes::WRONG_MACHINE));
    mv(&mut c, &here).unwrap();
    run(&mut c, "a").unwrap();
    assert_eq!(
        mv(&mut c, "elsewhere").unwrap_err().code(),
        Some(codes::CONFLICT)
    );
}

#[test]
fn harness_not_installed() {
    let d = TestDaemon::with_fake("[harnesses.ghost]\ncommand = [\"/nonexistent/ghost\"]");
    let mut c = d.client();
    create(&mut c, AgentSpec::new("g", "ghost", d.project("g")));
    let e = run(&mut c, "g").unwrap_err();
    assert_eq!(e.code(), Some(codes::HARNESS_NOT_INSTALLED));
    assert!(e.to_string().contains("not installed"), "{e}");
    assert_eq!(get(&mut c, "g").unwrap().state, AgentState::Created);
}

struct ExecResult {
    stdout: String,
    stderr: String,
    pty: String,
    exit: ExecExit,
}

fn collect(c: &mut Client, exec_id: u64) -> ExecResult {
    let mut r = ExecResult {
        stdout: String::new(),
        stderr: String::new(),
        pty: String::new(),
        exit: ExecExit {
            exec_id,
            code: None,
            signal: None,
        },
    };
    loop {
        let n = c.next_notification().unwrap();
        match n.method.as_str() {
            EXEC_OUTPUT => {
                let o: ExecOutput = serde_json::from_value(n.params).unwrap();
                assert_eq!(o.exec_id, exec_id);
                let text = String::from_utf8_lossy(&base64::decode(&o.data).unwrap()).into_owned();
                match o.stream {
                    ExecStream::Stdout => r.stdout += &text,
                    ExecStream::Stderr => r.stderr += &text,
                    ExecStream::Pty => r.pty += &text,
                }
            }
            EXEC_EXIT => {
                r.exit = serde_json::from_value(n.params).unwrap();
                return r;
            }
            _ => {}
        }
    }
}

#[test]
fn exec_runs_in_agent_dir_with_agent_env() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut s = spec(&d, "a");
    s.env.insert("FOO".into(), "bar".into());
    create(&mut c, s.clone());
    let started = c
        .call::<AgentExec>(&ExecParams {
            name: "a".into(),
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "pwd; echo $FOO $CORTADIS_AGENT; echo oops >&2; exit 4".into(),
            ],
            ..Default::default()
        })
        .unwrap();
    let canon = std::fs::canonicalize(&s.dir).unwrap().display().to_string();
    assert_eq!(started.workdir, canon);
    let r = collect(&mut c, started.exec_id);
    assert_eq!(r.stdout, format!("{canon}\nbar a\n"));
    assert_eq!(r.stderr, "oops\n");
    assert_eq!(r.exit.code, Some(4));

    // stdin
    let started = c
        .call::<AgentExec>(&ExecParams {
            name: "a".into(),
            command: vec!["cat".into()],
            ..Default::default()
        })
        .unwrap();
    c.call::<ExecInput>(&ExecInputParams {
        exec_id: started.exec_id,
        data: base64::encode(b"hi there"),
        eof: true,
    })
    .unwrap();
    let r = collect(&mut c, started.exec_id);
    assert_eq!(r.stdout, "hi there");
    assert_eq!(r.exit.code, Some(0));
    assert!(
        logs(&mut c, "a")
            .iter()
            .any(|l| l.contains("owner ran: cat"))
    );

    // Another connection cannot drive this exec.
    let e = d
        .client()
        .call::<ExecInput>(&ExecInputParams {
            exec_id: started.exec_id,
            data: String::new(),
            eof: false,
        })
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::NOT_FOUND));
}

#[test]
fn exec_tty_shell_is_marked_and_logged() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    create(&mut c, spec(&d, "a"));
    let started = c
        .call::<AgentExec>(&ExecParams {
            name: "a".into(),
            command: vec!["/bin/sh".into()],
            tty: true,
            rows: 30,
            cols: 100,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(get(&mut c, "a").unwrap().shells, 1);
    c.call::<ExecResize>(&ExecResizeParams {
        exec_id: started.exec_id,
        rows: 40,
        cols: 120,
    })
    .unwrap();
    c.call::<ExecInput>(&ExecInputParams {
        exec_id: started.exec_id,
        data: base64::encode(b"stty size; echo agent=$CORTADIS_AGENT tty=$TERM; exit 7\n"),
        eof: false,
    })
    .unwrap();
    let r = collect(&mut c, started.exec_id);
    assert!(r.pty.contains("40 120"), "{:?}", r.pty);
    assert!(r.pty.contains("agent=a tty=xterm-256color"), "{:?}", r.pty);
    assert_eq!(r.exit.code, Some(7));
    wait_state(&mut c, "a", |i| i.shells == 0);
    let lines = logs(&mut c, "a");
    assert!(
        lines.iter().any(|l| l.contains("owner opened a shell")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.contains("shell closed")),
        "{lines:?}"
    );
}

#[test]
fn exec_killed_when_connection_closes() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    create(&mut c, spec(&d, "a"));
    let started = c
        .call::<AgentExec>(&ExecParams {
            name: "a".into(),
            command: vec!["sleep".into(), "60".into()],
            ..Default::default()
        })
        .unwrap();
    drop(c);
    // SAFETY: probing a pid with signal 0.
    wait_for(10, || {
        (unsafe { libc::kill(started.pid as i32, 0) } != 0).then_some(())
    });
}

#[test]
fn decisions_empty_and_unknown_id() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let list = c.call::<DecisionList>(&Default::default()).unwrap();
    assert!(list.is_empty());
    let e = c
        .call::<DecisionAnswer>(&cortadis_daemon_protocol::decision::DecisionAnswerParams {
            id: "x".into(),
            option: Some("allow".into()),
            text: None,
            via: "cli".into(),
        })
        .unwrap_err();
    assert_eq!(e.code(), Some(codes::NOT_FOUND));
}

#[test]
fn status_counts_agents() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    create(&mut c, spec(&d, "a"));
    create(&mut c, spec(&d, "b"));
    run(&mut c, "a").unwrap();
    let st = c.call::<DaemonStatus>(&()).unwrap();
    assert_eq!((st.agents_total, st.agents_running), (2, 1));
    assert!(st.max_running >= 1);
}
