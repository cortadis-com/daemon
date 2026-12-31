//! The daemon commands against a small fake daemon that speaks the real protocol (types
//! from cortadis-daemon-protocol, see tests/fake), with `--json` outputs snapshot tested in
//! tests/snapshots/. `UPDATE_SNAPSHOTS=1 cargo test -p cortadis-cli` rewrites them.

// The CLI and the fake daemon's Unix socket are Unix only (see src/main.rs).
#![cfg(unix)]

mod fake;

use cortadis_daemon_protocol::events::Event;
use fake::*;
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Running the CLI against the fake.
trait Run {
    fn run(&self, args: &[&str]) -> Output;
    fn json(&self, args: &[&str]) -> Value;
}

impl Run for Fake {
    fn run(&self, args: &[&str]) -> Output {
        run_with(&self.dir, &self.socket(), args, None)
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut a = vec!["--json"];
        a.extend_from_slice(args);
        let out = self.run(&a);
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "{args:?}: not JSON ({e}): {}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
    }
}

fn run_with(home: &Path, socket: &Path, args: &[&str], stdin: Option<&str>) -> Output {
    run_env(home, socket, args, stdin, &[])
}

fn run_env(
    home: &Path,
    socket: &Path,
    args: &[&str],
    stdin: Option<&str>,
    env: &[(&str, &str)],
) -> Output {
    // nextest runs from an archive in CI, where only its runtime variable is right.
    // The development build's CLI is `cortadis-dev` (its `cortadis` file refuses to run).
    #[cfg(not(feature = "dev"))]
    let bin = std::env::var("NEXTEST_BIN_EXE_cortadis")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_cortadis").to_string());
    #[cfg(feature = "dev")]
    let bin = std::env::var("NEXTEST_BIN_EXE_cortadis-dev")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_cortadis-dev").to_string());
    let mut c = Command::new(bin);
    c.args(args)
        .env("HOME", home)
        .env("CORTADIS_HOME", home)
        .env("CORTADIS_DAEMON_SOCKET", socket)
        .env_remove("CORTADIS_SOCKET")
        .env_remove("CORTADIS_ENV")
        .env("NO_COLOR", "1")
        .envs(env.iter().copied())
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn().unwrap();
    if let Some(input) = stdin {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    child.wait_with_output().unwrap()
}

/// Compare with tests/snapshots/<name>.json (written when missing or with UPDATE_SNAPSHOTS).
fn snapshot(name: &str, v: &Value) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/snapshots")
        .join(format!("{name}.json"));
    // Workspace builds turn on serde_json's `preserve_order`; snapshots keep sorted keys.
    let mut v = v.clone();
    v.sort_all_objects();
    let got = format!("{}\n", serde_json::to_string_pretty(&v).unwrap());
    // One set of snapshots for both builds: the development build names `cortadisd-dev`
    // and `cortadis-dev` where production names `cortadisd` and `cortadis`.
    #[cfg(feature = "dev")]
    let got = got
        .replace("cortadisd-dev", "cortadisd")
        .replace("cortadis-dev", "cortadis");
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() || !path.exists() {
        assert!(
            std::env::var_os("CI").is_none() || std::env::var_os("UPDATE_SNAPSHOTS").is_some(),
            "missing snapshot {name} in CI"
        );
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &got).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        got, want,
        "snapshot {name} changed; rerun with UPDATE_SNAPSHOTS=1 if that is intended"
    );
}

fn create_reviewer(f: &Fake) -> Value {
    f.json(&[
        "agent",
        "create",
        "reviewer",
        "--harness",
        "claude-code",
        "--dir",
        "/work/app",
        "--room",
        "#eng",
        "--env",
        "LOG=debug",
        "--mount",
        "/data:ro",
        "--cpus",
        "2",
        "--memory",
        "4G",
        "--wall-time",
        "2h",
        "--worktree",
        "auto",
        "--trust",
        "org=run,outside=approve",
        "--decision-on-timeout",
        "recommended",
    ])
}

#[test]
fn agent_lifecycle_json() {
    let f = Fake::start();
    snapshot("agent_create", &create_reviewer(&f));
    snapshot(
        "agent_update",
        &f.json(&[
            "agent",
            "update",
            "reviewer",
            "--room",
            "#ops",
            "--room-rm",
            "#eng",
            "--env-rm",
            "LOG",
            "--cpus",
            "unset",
            "--isolation",
            "vm",
        ]),
    );
    snapshot("agent_inspect", &f.json(&["agent", "inspect", "reviewer"]));
    snapshot("run", &f.json(&["run", "reviewer", "-p", "hello"]));
    snapshot("ps", &f.json(&["ps"]));
    snapshot("stop", &f.json(&["stop", "reviewer"]));
    snapshot("ps_all", &f.json(&["ps", "-a"]));
    snapshot("restart", &f.json(&["restart", "reviewer"]));
    snapshot(
        "prompt",
        &f.json(&["prompt", "reviewer", "review", "the", "PR"]),
    );
    snapshot("logs", &f.json(&["logs", "reviewer", "-n", "2"]));
    snapshot("join", &f.json(&["agent", "join", "reviewer", "#design"]));
    snapshot("leave", &f.json(&["agent", "leave", "reviewer", "#design"]));
    snapshot(
        "move",
        &f.json(&["agent", "move", "reviewer", "--to", "studio"]),
    );
    snapshot("rm", &f.json(&["agent", "rm", "reviewer"]));
    snapshot("daemon_status", &f.json(&["daemon", "status"]));
}

#[test]
fn agent_ls_lists_every_cortadis_agent_by_where_it_runs() {
    let f = Fake::start();
    create_reviewer(&f);
    {
        let mut s = f.state.lock().unwrap();
        s.remote.push(remote("nightly", Some("studio")));
        s.remote.push(remote("helper", None));
    }
    let v = f.json(&["agent", "ls"]);
    snapshot("agent_ls", &v);
    let dir: cortadis_daemon_protocol::agent::Directory = serde_json::from_value(v).unwrap();
    let places: Vec<(&str, &str)> = dir
        .agents
        .iter()
        .map(|e| (e.name.as_str(), e.place()))
        .collect();
    assert_eq!(
        places,
        [
            ("reviewer", "here"),
            ("nightly", "elsewhere"),
            ("helper", "cloud")
        ]
    );
    let text = human(&f.run(&["agent", "ls"]));
    assert!(text.starts_with("NAME"), "{text}");
    for want in [
        "this machine",
        "claude-code",
        "on studio",
        "Cortadis only",
        "@ada/helper",
    ] {
        assert!(text.contains(want), "{want}: {text}");
    }
}

#[test]
fn create_needs_sign_in_and_move_for_another_machines_agent() {
    let f = Fake::start();
    f.state.lock().unwrap().signed_out = true;
    let out = f.run(&[
        "--json",
        "agent",
        "create",
        "rev",
        "--harness",
        "claude-code",
        "--dir",
        "/w",
    ]);
    assert_eq!(
        out.status.code(),
        Some(15),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let e: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(e["error"]["kind"], "NOT_SIGNED_IN");
    assert!(
        e["error"]["hint"].as_str().unwrap().contains("login"),
        "{e}"
    );
    assert!(f.state.lock().unwrap().agents.is_empty());

    let status = f.run(&["daemon", "status"]);
    assert_eq!(status.status.code(), Some(15));
    let text = String::from_utf8_lossy(&status.stderr);
    assert!(
        text.contains("your sign-in expired") && text.contains("login"),
        "{text}"
    );
    let status_json = f.run(&["--json", "daemon", "status"]);
    assert_eq!(status_json.status.code(), Some(15));
    let body: Value = serde_json::from_slice(&status_json.stdout).unwrap();
    assert_eq!(body["link"]["state"], "signed_out");
    assert_eq!(body["link"]["reason"], "expired");

    {
        let mut s = f.state.lock().unwrap();
        s.signed_out = false;
    }
    create_reviewer(&f);
    f.state.lock().unwrap().signed_out = true;
    let join = f.run(&["agent", "join", "reviewer", "#ops"]);
    assert_eq!(join.status.code(), Some(15));
    let run = f.run(&["run", "reviewer"]);
    assert_eq!(run.status.code(), Some(15));
    let ps = f.run(&["ps"]);
    let ps_text = String::from_utf8_lossy(&ps.stdout);
    assert!(
        ps_text.contains("your sign-in expired") && ps_text.contains("login"),
        "{ps_text}"
    );

    // Signed in: an agent of that name on another machine needs --move.
    {
        let mut s = f.state.lock().unwrap();
        s.signed_out = false;
        s.remote.push(remote("nightly", Some("studio")));
    }
    let out = f.run(&[
        "--json",
        "agent",
        "create",
        "nightly",
        "--harness",
        "claude-code",
        "--dir",
        "/w",
    ]);
    assert_eq!(
        out.status.code(),
        Some(5),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let e: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert!(
        e["error"]["hint"].as_str().unwrap().contains("--move"),
        "{e}"
    );
    let v = f.json(&[
        "agent",
        "create",
        "nightly",
        "--harness",
        "claude-code",
        "--dir",
        "/w",
        "--move",
    ]);
    assert_eq!(v["cortadis"]["handle"], "@ada/nightly");
    assert!(f.state.lock().unwrap().remote.is_empty());
    let text = human(&f.run(&[
        "agent",
        "create",
        "solo",
        "--harness",
        "claude-code",
        "--dir",
        "/w",
    ]));
    assert!(text.contains("@ada/solo on Cortadis"), "{text}");
}

#[test]
fn rm_keeps_the_cortadis_agent_unless_retired() {
    let f = Fake::start();
    create_reviewer(&f);
    let text = human(&f.run(&["agent", "rm", "reviewer"]));
    assert!(text.contains("stays"), "{text}");
    {
        let s = f.state.lock().unwrap();
        assert!(s.retired.is_empty());
        assert_eq!(
            s.remote.iter().map(|e| e.place()).collect::<Vec<_>>(),
            ["cloud"]
        );
    }
    create_reviewer(&f);
    let text = human(&f.run(&["agent", "rm", "reviewer", "--retire"]));
    assert!(text.contains("retired"), "{text}");
    let s = f.state.lock().unwrap();
    assert_eq!(s.retired, ["reviewer"]);
    assert!(s.remote.is_empty() && s.agents.is_empty());
}

#[test]
fn run_creates_from_flags_with_rm() {
    let f = Fake::start();
    let v = f.json(&[
        "run",
        "scratch",
        "--harness",
        "codex",
        "--dir",
        "/work/x",
        "--rm",
    ]);
    assert_eq!(v["state"], "running");
    assert_eq!(v["spec"]["harness"], "codex");
}

#[test]
fn inspect_format_round_trips_through_create() {
    let f = Fake::start();
    create_reviewer(&f);
    for format in ["toml", "json"] {
        let out = f.run(&["agent", "inspect", "reviewer", "--format", format]);
        assert!(out.status.success());
        let file = f.dir.join(format!("spec.{format}"));
        std::fs::write(&file, &out.stdout).unwrap();
        let copy = f.json(&["agent", "create", "copy", "-f", file.to_str().unwrap()]);
        let orig = f.json(&["agent", "inspect", "reviewer"]);
        let mut want = orig["spec"].clone();
        want["name"] = json!("copy");
        assert_eq!(copy["spec"], want, "{format}");
        f.run(&["agent", "rm", "copy"]);
    }
    if let Ok(text) = std::fs::read_to_string(f.dir.join("spec.toml")) {
        assert!(text.contains("harness = \"claude-code\""));
    }
}

#[test]
fn logs_follow_prints_json_lines() {
    let f = Fake::start();
    create_reviewer(&f);
    let out = f.run(&["--json", "logs", "-f", "reviewer"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    snapshot("logs_follow", &Value::Array(lines));
}

#[test]
fn exec_streams_output_and_passes_the_exit_code() {
    let f = Fake::start();
    create_reviewer(&f);
    let out = f.run(&["exec", "--env", "X=1", "reviewer", "--", "echo", "hi"]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "echo hi X=1\n");
    let out = f.run(&["exec", "reviewer", "--", "fail", "now"]);
    assert_eq!(out.status.code(), Some(3));
}

#[test]
fn decisions_decide_and_approve() {
    let f = Fake::start();
    snapshot("decisions", &f.json(&["decisions", "--agent", "reviewer"]));
    assert_eq!(f.json(&["decisions", "--agent", "nobody"]), json!([]));
    snapshot("approve", &f.json(&["approve", "dec-1"]));
    // The second answer loses.
    let out = f.run(&["--json", "decide", "dec-1", "reject"]);
    assert_eq!(out.status.code(), Some(5));
    let e: Value = serde_json::from_slice(&out.stderr).unwrap();
    snapshot("decide_conflict", &e);
    let out = f.run(&["deny", "dec-404"]);
    assert_eq!(out.status.code(), Some(4));
}

#[test]
fn errors_have_stable_codes_and_hints() {
    let f = Fake::start();
    create_reviewer(&f);
    f.json(&["harness", "disable", "codex"]);
    let cases: &[(&[&str], i32, &str)] = &[
        (
            &[
                "agent",
                "create",
                "reviewer",
                "--harness",
                "codex",
                "--dir",
                "/w",
            ],
            5,
            "ALREADY_EXISTS",
        ),
        (
            &[
                "agent",
                "create",
                "Bad Name",
                "--harness",
                "codex",
                "--dir",
                "/w",
            ],
            8,
            "INVALID_SPEC",
        ),
        (&["agent", "inspect", "ghost"], 4, "NOT_FOUND"),
        (
            &["run", "busy", "--harness", "claude-code", "--dir", "/w"],
            6,
            "AT_CAPACITY",
        ),
        (
            &["run", "nope", "--harness", "missing", "--dir", "/w"],
            9,
            "HARNESS_NOT_INSTALLED",
        ),
        (&["daemon", "report", "claude-code"], 9, "NOT_YET"),
        (
            &["run", "dis", "--harness", "codex", "--dir", "/w"],
            9,
            "HARNESS_DISABLED",
        ),
        (
            &["run", "brk", "--harness", "broken", "--dir", "/w"],
            11,
            "HARNESS_ERROR",
        ),
    ];
    let mut all = Vec::new();
    for (args, code, kind) in cases {
        let mut a = vec!["--json"];
        a.extend_from_slice(args);
        let out = f.run(&a);
        assert_eq!(
            out.status.code(),
            Some(*code),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let e: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(e["error"]["kind"], *kind, "{args:?}");
        assert!(e["error"]["hint"].is_string(), "{args:?} has no hint");
        all.push(e);
    }
    snapshot("errors", &Value::Array(all));
    // Human errors say what to do next.
    let out = f.run(&["run", "reviewer"]);
    assert!(out.status.success());
    let out = f.run(&["run", "reviewer"]);
    assert_eq!(out.status.code(), Some(5));
    assert!(String::from_utf8_lossy(&out.stderr).contains("next: "));
}

#[test]
fn not_running_exits_3() {
    let dir = std::env::temp_dir().join(format!("cortadis-none-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = run_with(&dir, &dir.join("missing.sock"), &["ps"], None);
    assert_eq!(out.status.code(), Some(3));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("not running") && err.contains("cortadisd"),
        "{err}"
    );
    let out = run_with(
        &dir,
        &dir.join("missing.sock"),
        &["--json", "daemon", "status"],
        None,
    );
    assert_eq!(out.status.code(), Some(3));
    let e: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(e["error"]["kind"], "DAEMON_NOT_RUNNING");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn human_tables_line_up() {
    let f = Fake::start();
    create_reviewer(&f);
    f.run(&["run", "reviewer"]);
    let out = f.run(&["ps"]);
    let text = String::from_utf8(out.stdout).unwrap();
    let mut lines = text.lines();
    let account = lines.next().unwrap();
    assert!(
        account.contains("signed in as @ada on cortadis.test") && account.contains("connected"),
        "{text}"
    );
    let head = lines.next().unwrap();
    let row = lines.next().unwrap();
    assert!(head.starts_with("NAME      STATE"), "{text}");
    assert_eq!(head.find("STATE"), row.find("running"), "{text}");
    assert_eq!(head.find("ISOLATION"), row.find("process"), "{text}");
}

#[test]
fn prompt_reads_stdin() {
    let f = Fake::start();
    create_reviewer(&f);
    let out = run_with(
        &f.dir,
        &f.socket(),
        &["--json", "prompt", "reviewer"],
        Some("from stdin\n"),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn human(out: &Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout.clone()).unwrap()
}

#[test]
fn harness_ls_enable_disable() {
    let f = Fake::start();
    snapshot("harness_ls", &f.json(&["harness", "ls", "--probe"]));
    snapshot("harness_disable", &f.json(&["harness", "disable", "codex"]));
    assert_eq!(f.json(&["harness", "ls"])[1]["enabled"], false);
    snapshot("harness_enable", &f.json(&["harness", "enable", "codex"]));
    let out = f.run(&["--json", "harness", "disable", "nope"]);
    assert_eq!(out.status.code(), Some(4));

    let text = human(&f.run(&["harness", "ls"]));
    let mut lines = text.lines();
    let head = lines.next().unwrap();
    assert!(head.starts_with("HARNESS"), "{text}");
    let claude = lines.next().unwrap();
    assert_eq!(head.find("STATE"), claude.find("ready"), "{text}");
    assert!(
        claude.contains("claude-agent-acp 0.120.1") && claude.contains("2.1.0"),
        "{text}"
    );
    assert!(
        text.contains(
            "codex: install its ACP adapter: `npm install -g @agentclientprotocol/codex-acp`"
        ),
        "{text}"
    );
    assert!(
        text.contains("gemini: 1.4.0 is outside >=0.20.0, <1.0.0"),
        "{text}"
    );
    assert!(
        text.contains("no adapter") && text.contains("needs adapter"),
        "{text}"
    );
    assert!(text.contains("cortadis harness ls --probe"), "{text}");
    f.run(&["harness", "disable", "codex"]);
    assert!(
        human(&f.run(&["harness", "ls"]))
            .lines()
            .nth(2)
            .unwrap()
            .contains("disabled")
    );
}

#[test]
fn harness_login_logout() {
    const TOKEN: &str = "sk-ant-oat01-TEST-TOKEN-0123456789";
    let f = Fake::start();
    // Piped: the token comes from stdin, is sent as is (trimmed), and never printed.
    let out = run_with(
        &f.dir,
        &f.socket(),
        &["harness", "login", "claude-code"],
        Some(&format!("{TOKEN}\n")),
    );
    let text = human(&out);
    assert!(
        text.contains("Stored a sign-in token for claude-code")
            && text.contains("CLAUDE_CODE_OAUTH_TOKEN"),
        "{text}"
    );
    assert!(!text.contains(TOKEN) && !String::from_utf8_lossy(&out.stderr).contains(TOKEN));
    assert_eq!(f.state.lock().unwrap().last_token.as_deref(), Some(TOKEN));
    let ls = f.json(&["harness", "ls"]);
    assert_eq!(
        (ls[0]["token_stored"].clone(), ls[1]["token_stored"].clone()),
        (json!(true), json!(false))
    );
    let text = human(&f.run(&["harness", "ls"]));
    assert!(text.lines().next().unwrap().contains("TOKEN"), "{text}");
    assert!(text.lines().nth(1).unwrap().contains("stored"), "{text}");
    assert!(
        !text.contains("claude-code: sandboxed agents need a sign-in token"),
        "{text}"
    );

    // Empty input is a usage error; a harness that takes no token says so.
    let out = run_with(
        &f.dir,
        &f.socket(),
        &["--json", "harness", "login", "codex"],
        Some(""),
    );
    assert_eq!(out.status.code(), Some(2));
    let out = run_with(
        &f.dir,
        &f.socket(),
        &["--json", "harness", "login", "gemini"],
        Some(TOKEN),
    );
    assert_eq!(out.status.code(), Some(9));

    let out = f.json(&["harness", "logout", "claude-code"]);
    assert_eq!(out["token_stored"], false);
    let text = human(&f.run(&["harness", "ls"]));
    assert!(text.contains("claude-code: sandboxed agents need a sign-in token: `cortadis harness login claude-code`"), "{text}");
}

#[test]
fn sandbox_refusals_have_exit_codes_and_hints() {
    let f = Fake::start();
    for (name, code, kind, hint) in [
        (
            "nosignin",
            13,
            "HARNESS_NOT_SIGNED_IN",
            "cortadis harness login claude-code",
        ),
        (
            "gitchanged",
            14,
            "GIT_CONFIG_CHANGED",
            "cortadis agent trust-git gitchanged",
        ),
    ] {
        f.json(&[
            "agent",
            "create",
            name,
            "--harness",
            "claude-code",
            "--dir",
            "/work/app",
        ]);
        let out = f.run(&["--json", "run", name]);
        assert_eq!(
            out.status.code(),
            Some(code),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let e: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(e["error"]["kind"], kind);
        // The development build names itself `cortadis-dev` in hints.
        assert!(
            e["error"]["hint"]
                .as_str()
                .unwrap()
                .replace("cortadis-dev ", "cortadis ")
                .contains(hint),
            "{e}"
        );
    }
}

#[test]
fn trust_git_json() {
    let f = Fake::start();
    f.json(&[
        "agent",
        "create",
        "gitchanged",
        "--harness",
        "claude-code",
        "--dir",
        "/work/app",
    ]);
    let refused = f.run(&["--json", "agent", "trust-git", "gitchanged"]);
    assert_eq!(refused.status.code(), Some(2));
    snapshot(
        "trust_git",
        &f.json(&["agent", "trust-git", "gitchanged", "--yes"]),
    );
    let text = human(&f.run(&["agent", "trust-git", "gitchanged", "--yes"]));
    assert!(
        text.contains("unchanged") || text.contains("Accepted"),
        "{text}"
    );
    f.json(&["run", "gitchanged"]);
}

#[test]
fn cancel_and_fresh_runs() {
    let f = Fake::start();
    create_reviewer(&f);
    f.json(&["run", "reviewer"]);
    snapshot("cancel", &f.json(&["cancel", "reviewer"]));
    assert!(human(&f.run(&["cancel", "reviewer"])).contains("Cancelling the turn of reviewer"));
    f.json(&["stop", "reviewer"]);
    let resumed = f.json(&["run", "reviewer"]);
    assert_eq!(resumed["session"]["resumed"], true);
    f.json(&["stop", "reviewer"]);
    let fresh = f.json(&["run", "reviewer", "--fresh"]);
    snapshot("run_fresh", &fresh);
    assert_eq!(fresh["session"]["resumed"], false);
    let out = f.run(&["--json", "cancel", "ghost"]);
    assert_eq!(out.status.code(), Some(4));
}

#[test]
fn paused_agents_say_why() {
    let f = Fake::start();
    f.json(&[
        "agent",
        "create",
        "gem",
        "--harness",
        "gemini",
        "--dir",
        "/w",
    ]);
    let run = f.json(&["run", "gem"]);
    assert_eq!(run["state"], "paused");
    snapshot("ps_paused", &f.json(&["ps", "-a"]));
    let ps = human(&f.run(&["ps", "-a"]));
    assert!(
        ps.contains("paused") && ps.contains("paused: gemini 1.4.0 is newer"),
        "{ps}"
    );
    let inspect = human(&f.run(&["agent", "inspect", "gem"]));
    assert!(
        inspect.contains("paused: gemini 1.4.0 is newer than this daemon supports"),
        "{inspect}"
    );
    assert!(inspect.contains("cortadis harness ls"), "{inspect}");
}

#[test]
fn inspect_shows_the_session() {
    let f = Fake::start();
    create_reviewer(&f);
    f.json(&["run", "reviewer"]);
    let text = human(&f.run(&["agent", "inspect", "reviewer"]));
    assert!(
        text.contains("permissions") && text.contains("ask"),
        "{text}"
    );
    assert!(
        text.contains("claude-agent-acp 0.120.1, mode default, session hs-1"),
        "{text}"
    );
    assert!(text.contains("context 29k/1M, $0.21, 1 turn"), "{text}");
}

#[test]
fn logs_follow_shows_live_partial_output() {
    let f = Fake::start();
    create_reviewer(&f);
    let text = human(&f.run(&["logs", "-f", "reviewer"]));
    // The pieces print as they come; the complete line finishes them, once.
    assert_eq!(text.matches("hello world").count(), 1, "{text}");
    assert!(text.lines().any(|l| l == "hello world"), "{text}");
    assert!(text.contains("thinking it over\n"), "{text}");
    assert!(
        text.contains("  Write notes.txt [edit] pending\n"),
        "{text}"
    );
    assert!(text.contains("  [x] look around\n  [ ] fix it\n"), "{text}");
}

#[test]
fn decisions_render_options_and_recommendation() {
    let f = Fake::start();
    let text = human(&f.run(&["decisions"]));
    assert!(text.starts_with("dec-1  reviewer  permission"), "{text}");
    assert!(text.contains("#eng"), "{text}");
    assert!(text.contains("  Allow git push origin main?\n"), "{text}");
    assert!(text.contains("  git push origin main\n"), "{text}");
    assert!(
        text.contains("  allow-once    Yes  (allow_once)\n"),
        "{text}"
    );
    assert!(
        text.contains("  reject        No  (reject_once)  recommended\n"),
        "{text}"
    );
    assert!(text.contains("cortadis decide ID OPTION"), "{text}");
    // `approve` picks the allow_once option by kind.
    assert_eq!(f.json(&["approve", "dec-1"])["option"], "allow-once");
}

#[test]
fn questions_and_plans_list_and_answer() {
    let f = Fake::start();
    f.emit(Event::DecisionRequested {
        decision: fake::question(),
    });
    f.emit(Event::DecisionRequested {
        decision: fake::plan(),
    });
    let list = f.json(&["decisions"]);
    snapshot("decisions_question_plan", &json!([list[1], list[2]]));
    let text = human(&f.run(&["decisions"]));
    assert!(text.contains("dec-2  reviewer  question"), "{text}");
    assert!(
        text.contains("  1       Postgres (Recommended)  (Scales)  recommended\n"),
        "{text}"
    );
    assert!(
        text.contains("  --text  or answer in your own words\n"),
        "{text}"
    );
    assert!(text.contains("dec-3  reviewer  plan"), "{text}");
    assert!(
        text.contains("  | 1. Add a cache\n  | 2. Test it\n"),
        "{text}"
    );
    assert!(text.contains("  changes  Change it"), "{text}");
    // A question by text; a plan with changes; approve and deny on a plan pick yes and no.
    let a = f.json(&["decide", "dec-2", "--text", "MySQL"]);
    assert_eq!(
        (a["option"].clone(), a["text"].clone()),
        (Value::Null, json!("MySQL"))
    );
    let a = f.json(&["decide", "dec-3", "changes", "--text", "use Redis"]);
    assert_eq!(
        (a["option"].clone(), a["text"].clone()),
        (json!("changes"), json!("use Redis"))
    );
    f.emit(Event::DecisionRequested {
        decision: fake::plan(),
    });
    assert_eq!(f.json(&["approve", "dec-3"])["option"], "yes");
    f.emit(Event::DecisionRequested {
        decision: fake::plan(),
    });
    assert_eq!(f.json(&["deny", "dec-3"])["option"], "no");
}

#[test]
fn daemon_install_and_uninstall() {
    let f = Fake::start();
    snapshot("daemon_install", &f.json(&["daemon", "install"]));
    snapshot("daemon_uninstall", &f.json(&["daemon", "uninstall"]));
    let text = human(&f.run(&["daemon", "install"]));
    assert!(
        text.contains(
            "Installed the login service com.cortadis.daemon (launchd)  running, pid 4242"
        ),
        "{text}"
    );

    // No daemon running: `cortadisd service install` does it.
    let dir = std::env::temp_dir().join(format!(
        "cortadis-svc-{}-{}",
        std::process::id(),
        rand_suffix()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join(cortadis_daemon_protocol::FLAVOR.daemon_bin);
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho \"$@\" > {}/args\necho '{}'\n",
            dir.display(),
            serde_json::to_string(&json!({
                "manager": "systemd", "name": "cortadis-daemon.service", "unit_path": "/u/cortadis-daemon.service",
                "installed": true, "loaded": true, "running": false, "log_path": "/l/service.log"
            }))
            .unwrap()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!("{}:/usr/bin:/bin", dir.display());
    let out = run_env(
        &dir,
        &dir.join("none.sock"),
        &["--json", "daemon", "install"],
        None,
        &[("PATH", &path)],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["name"], "cortadis-daemon.service");
    assert_eq!(
        std::fs::read_to_string(dir.join("args")).unwrap().trim(),
        "service install"
    );
    // A cortadisd that fails says so.
    std::fs::write(
        &script,
        "#!/bin/sh\necho 'launchctl bootstrap failed' >&2\nexit 1\n",
    )
    .unwrap();
    let out = run_env(
        &dir,
        &dir.join("none.sock"),
        &["--json", "daemon", "uninstall"],
        None,
        &[("PATH", &path)],
    );
    assert_eq!(
        out.status.code(),
        Some(12),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let e: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(e["error"]["kind"], "SERVICE_FAILED");
    assert!(
        e["error"]["message"]
            .as_str()
            .unwrap()
            .contains("launchctl bootstrap failed")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn transcripts_list_read_and_export() {
    let f = Fake::start();
    create_reviewer(&f);
    snapshot("transcripts", &f.json(&["transcripts", "reviewer"]));
    let text = human(&f.run(&["transcripts", "reviewer"]));
    assert!(
        text.contains("1798473600-3") && text.contains("local"),
        "{text}"
    );

    // Both pages, joined.
    let v = f.json(&["transcript", "reviewer"]);
    assert_eq!(v["records"].as_array().unwrap().len(), 5);
    assert_eq!(v["info"]["id"], "1798473600-3");
    let text = human(&f.run(&["transcript", "reviewer", "3"]));
    assert!(
        text.contains("> review the PR")
            && text.contains("Looks good.")
            && text.contains("session ended: stopped"),
        "{text}"
    );

    let out = f.run(&["transcript", "reviewer", "last", "--export", "md"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("# reviewer: session 3\n"));
    let out = f.run(&[
        "transcript",
        "reviewer",
        "1798473600-3",
        "--export",
        "jsonl",
    ]);
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 5);

    let out = f.run(&["transcript", "reviewer", "nope"]);
    assert_eq!(out.status.code(), Some(4));
    let out = f.run(&["transcripts", "nobody"]);
    assert_eq!(out.status.code(), Some(4));
}
