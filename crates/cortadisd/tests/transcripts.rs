#![cfg(unix)]
//! Session transcripts end to end against the fake agent: records read
//! back over the API, encrypted on disk, secrets redacted, exports, sync
//! only when on, removal with the agent, and the uninstall wipe.

mod common;

use std::path::Path;

use common::*;
use cortadis_daemon_protocol::agent::*;
use cortadis_daemon_protocol::client::Client;
use cortadis_daemon_protocol::events::{Event, EventNotification, OutputStream, SubscribeParams};
use cortadis_daemon_protocol::methods::*;
use cortadis_daemon_protocol::rpc::codes;
use cortadis_daemon_protocol::service::UninstallParams;
use cortadis_daemon_protocol::transcript::*;

const SECRET: &str = "supersecret-value-123";

fn spec(d: &TestDaemon, name: &str) -> AgentSpec {
    let mut s = AgentSpec::new(name, "fake", d.project(name));
    s.env
        .insert("FAKE_ACP_STATE".into(), d.project("fake-state"));
    s.env.insert("SERVICE_API_TOKEN".into(), SECRET.into());
    s.mounts.push(Mount {
        path: d.project("fake-state"),
        read_only: false,
    });
    s
}

fn turn_ended(ev: &mut Client) {
    loop {
        let n = ev.next_notification().expect("event");
        let e: EventNotification = serde_json::from_value(n.params).unwrap();
        if matches!(e.event, Event::SessionTurnEnded { .. }) {
            return;
        }
    }
}

/// Run one session with these prompts and stop it.
fn session(d: &TestDaemon, c: &mut Client, name: &str, prompts: &[&str]) {
    let mut ev = d.client();
    ev.call::<Subscribe>(&SubscribeParams {
        topics: vec![],
        agent: Some(name.into()),
    })
    .unwrap();
    for p in prompts {
        c.call::<AgentPrompt>(&PromptParams {
            name: name.into(),
            text: (*p).into(),
            ..Default::default()
        })
        .unwrap();
        turn_ended(&mut ev);
    }
    c.call::<AgentStop>(&NameParams { name: name.into() })
        .unwrap();
    // The transcript closes right after the session's exit is reported.
    wait_for(10, || {
        list(c, name)
            .first()
            .is_some_and(|t| !t.active)
            .then_some(())
    });
}

fn list(c: &mut Client, name: &str) -> Vec<TranscriptInfo> {
    c.call::<TranscriptList>(&TranscriptListParams { agent: name.into() })
        .unwrap()
}

fn files_contain(dir: &Path, needle: &str) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    rd.flatten().any(|e| {
        let p = e.path();
        if p.is_dir() {
            return files_contain(&p, needle);
        }
        std::fs::read(&p)
            .map(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
            .unwrap_or(false)
    })
}

#[test]
fn transcripts_end_to_end() {
    let home = Home::new();
    home.write("daemon.toml", &fake_config(""));
    let sync_dir = home.0.join("synced");
    let d = TestDaemon::start_with(home, &[("CORTADIS_SYNC_DIR", sync_dir.to_str().unwrap())]);
    let mut c = d.client();
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "a"),
        move_here: false,
    })
    .unwrap();

    session(&d, &mut c, "a", &[&format!("say {SECRET} please"), "tool"]);

    let l = list(&mut c, "a");
    assert_eq!(l.len(), 1, "{l:?}");
    let t = &l[0];
    assert_eq!((t.turns, t.active, t.synced), (2, false, false));
    assert!(t.ended_at.is_some() && t.size > 0 && t.harness == "fake");

    // Read back, paged.
    let page = c
        .call::<TranscriptGet>(&TranscriptGetParams {
            agent: "a".into(),
            session: "last".into(),
            from: None,
            limit: Some(3),
        })
        .unwrap();
    assert_eq!(page.records.len(), 3);
    assert_eq!(page.next, Some(3));
    assert!(matches!(page.records[0].entry, Entry::Start { .. }));
    let all = c
        .call::<TranscriptGet>(&TranscriptGetParams {
            agent: "a".into(),
            session: t.id.clone(),
            from: None,
            limit: None,
        })
        .unwrap();
    assert!(all.next.is_none());
    let e: Vec<&Entry> = all.records.iter().map(|r| &r.entry).collect();
    assert!(e.iter().any(|e| matches!(e, Entry::Prompt { text, origin: Origin::Owner, .. } if text == "say [redacted] please")), "{e:?}");
    assert!(e.iter().any(|e| matches!(e, Entry::Output { stream: OutputStream::Agent, text } if text.contains("echo: say [redacted] please"))), "{e:?}");
    assert!(
        e.iter()
            .any(|e| matches!(e, Entry::Tool { title: Some(t), .. } if t == "Read README.md")),
        "{e:?}"
    );
    assert_eq!(
        e.iter()
            .filter(|e| matches!(e, Entry::TurnEnded { .. }))
            .count(),
        2
    );
    assert!(matches!(e.last(), Some(Entry::End { reason, .. }) if reason == "stopped"));
    let json = serde_json::to_string(&all.records).unwrap();
    assert!(!json.contains(SECRET));

    // Encrypted at rest: no record text in the files.
    let tdir = d.home.0.join("transcripts/a");
    assert!(tdir.join(format!("{}.tr", t.id)).exists());
    for needle in ["echo: say", "README", SECRET] {
        assert!(!files_contain(&tdir, needle), "{needle} on disk");
    }

    // Exports.
    let md = c
        .call::<TranscriptExport>(&TranscriptExportParams {
            agent: "a".into(),
            session: t.session.to_string(),
            format: ExportFormat::Markdown,
        })
        .unwrap();
    assert!(md.content.contains("## Prompt (owner)"), "{}", md.content);
    assert!(md.content.contains("- tool: Read README.md"));
    let jl = c
        .call::<TranscriptExport>(&TranscriptExportParams {
            agent: "a".into(),
            session: t.id.clone(),
            format: ExportFormat::Jsonl,
        })
        .unwrap();
    assert_eq!(jl.content.lines().count(), all.records.len());
    let first: Record = serde_json::from_str(jl.content.lines().next().unwrap()).unwrap();
    assert_eq!(first, all.records[0]);

    // Sync is off: nothing left the machine.
    assert!(!sync_dir.exists(), "sync off but something was uploaded");

    // Sync on: the next finished session is uploaded.
    c.call::<AgentUpdate>(&UpdateParams {
        name: "a".into(),
        patch: AgentPatch {
            sync: Some(SyncMode::On),
            ..Default::default()
        },
    })
    .unwrap();
    session(&d, &mut c, "a", &["hello"]);
    let newest = wait_for(10, || {
        let l = list(&mut c, "a");
        (l.len() == 2 && l[0].synced).then(|| l[0].id.clone())
    });
    let up = sync_dir.join("a").join(format!("{newest}.jsonl"));
    assert!(std::fs::read_to_string(up).unwrap().contains("echo: hello"));
    assert_eq!(std::fs::read_dir(sync_dir.join("a")).unwrap().count(), 1);

    let err = c
        .call::<TranscriptGet>(&TranscriptGetParams {
            agent: "a".into(),
            session: "nope".into(),
            from: None,
            limit: None,
        })
        .unwrap_err();
    assert_eq!(err.code(), Some(codes::NOT_FOUND));

    // Removing the agent removes its transcripts and their key.
    c.call::<AgentRm>(&RmParams {
        name: "a".into(),
        retire: false,
    })
    .unwrap();
    assert!(!tdir.exists());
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

/// `agent.logs` reads the transcript store; no plaintext log is written,
/// and an old plaintext one is copied in on start and left on disk.
#[test]
fn session_log_is_encrypted_and_migrated() {
    let home = Home::new();
    home.write("daemon.toml", &fake_config(""));
    let d = TestDaemon::start_in(home);
    let mut c = d.client();
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "a"),
        move_here: false,
    })
    .unwrap();
    session(&d, &mut c, "a", &[&format!("say {SECRET} please")]);
    let lines = logs(&mut c, "a");
    let text = lines.join("\n");
    assert!(text.contains("echo: say [redacted] please"), "{text}");
    assert!(text.contains("> say [redacted] please"), "{text}");
    assert!(!text.contains(SECRET));
    let tail = c
        .call::<AgentLogs>(&LogsParams {
            name: "a".into(),
            follow: false,
            tail: Some(2),
        })
        .unwrap()
        .lines;
    assert_eq!(tail, lines[lines.len() - 2..]);
    let tdir = d.home.0.join("transcripts/a");
    assert!(tdir.join("history.tr").exists());
    for needle in ["echo: say", "-- turn ended", SECRET] {
        assert!(!files_contain(&tdir, needle), "{needle} on disk");
    }
    assert!(!tdir.join("session.log").exists());

    // An older daemon's plaintext log: copied in once, files left readable.
    let (home, _) = d.stop();
    std::fs::remove_dir_all(home.0.join("transcripts/a")).unwrap();
    home.write("logs/agents/a.log.1", "old line one\n");
    home.write("logs/agents/a.log", "old line two\nold line three\n");
    home.write("logs/agents/gone.log", "an agent that no longer exists\n");
    let d = TestDaemon::start_in(home);
    let mut c = d.client();
    assert_eq!(
        logs(&mut c, "a"),
        ["old line one", "old line two", "old line three"]
    );
    assert!(d.home.0.join("logs/agents/a.log").exists());
    assert!(d.home.0.join("logs/agents/a.log.1").exists());
    assert!(d.home.0.join("logs/agents/gone.log").exists());
    assert!(!files_contain(&d.home.0.join("transcripts"), "old line"));
}

/// Every complete line a follower got until the session exited, as the
/// plaintext log would have stored it.
fn followed(f: &mut Client, sub: u64, text: &mut String) {
    loop {
        let n = f.next_notification().expect("event");
        let e: EventNotification = serde_json::from_value(n.params).unwrap();
        assert_eq!(e.subscription, sub);
        match e.event {
            Event::SessionOutput {
                line,
                partial: false,
                ..
            } => {
                text.push_str(&line);
                text.push('\n');
            }
            Event::SessionExited { .. } => return,
            _ => {}
        }
    }
}

/// Follow streams the published lines, and reading back (whole or tail)
/// gives exactly those lines.
#[test]
fn followed_lines_are_the_lines_read_back() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "a"),
        move_here: false,
    })
    .unwrap();
    let mut f = d.client();
    let r = f
        .call::<AgentLogs>(&LogsParams {
            name: "a".into(),
            follow: true,
            tail: None,
        })
        .unwrap();
    assert!(r.lines.is_empty());
    let sub = r.subscription.unwrap();

    // A line outside any session.
    c.call::<AgentExec>(&cortadis_daemon_protocol::exec::ExecParams {
        name: "a".into(),
        command: vec!["/bin/echo".into()],
        ..Default::default()
    })
    .unwrap();
    session(
        &d,
        &mut c,
        "a",
        &[
            r#"chunks ["first half, ", "second half\n\nafter a blank line\n", null, "done"]"#,
            "two\nlines\n",
        ],
    );
    let mut text = String::new();
    followed(&mut f, sub, &mut text);
    let want: Vec<String> = text.lines().map(str::to_string).collect();
    for line in ["first half, second half", "", "after a blank line", "done"] {
        assert!(want.iter().any(|l| l == line), "{line:?} in {want:#?}");
    }
    assert!(text.contains("-- owner ran: "), "{text}");
    assert_eq!(logs(&mut c, "a"), want);

    // Following again starts from the tail of what is stored.
    let mut g = d.client();
    let r = g
        .call::<AgentLogs>(&LogsParams {
            name: "a".into(),
            follow: true,
            tail: Some(4),
        })
        .unwrap();
    assert_eq!(r.lines, want[want.len() - 4..]);
    session(&d, &mut c, "a", &["again"]);
    followed(&mut g, r.subscription.unwrap(), &mut text);
    let want: Vec<String> = text.lines().map(str::to_string).collect();
    assert!(text.contains("echo: again"), "{text}");
    assert_eq!(logs(&mut c, "a"), want);
    assert!(!files_contain(&d.home.0.join("logs"), "after a blank line"));
}

#[test]
fn uninstall_wipe_deletes_all_daemon_data() {
    let home = Home::new();
    home.write("daemon.toml", &fake_config(""));
    let user_home = home.0.join("userhome");
    std::fs::create_dir_all(&user_home).unwrap();
    let rec = home.0.join("commands.txt");
    let rec_env = format!("record:{}", rec.display());
    let mut d = TestDaemon::start_with(
        home,
        &[
            ("HOME", user_home.to_str().unwrap()),
            ("XDG_CONFIG_HOME", ""),
            ("CORTADIS_SERVICE_RUNNER", &rec_env),
        ],
    );
    let mut c = d.client();
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "a"),
        move_here: false,
    })
    .unwrap();
    session(&d, &mut c, "a", &["hello"]);
    assert!(d.home.0.join("transcripts/a").exists());

    let st = c
        .call::<ServiceUninstall>(&UninstallParams { wipe: true })
        .unwrap();
    assert!(st.note.unwrap().contains("deleted"));
    let status = wait_for(10, || d.child.try_wait().unwrap());
    assert!(status.success());
    for gone in ["agents", "transcripts", "logs", "state", "daemon.toml"] {
        assert!(!d.home.0.join(gone).exists(), "{gone} survived the wipe");
    }
    // Other things in the folder stay.
    assert!(user_home.exists());
}

/// Dashboard history is `agent.logs` with a tail; those lines come from
/// the transcript store after a live session.
#[test]
fn dashboard_history_reads_transcripts() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    c.call::<AgentCreate>(&CreateParams {
        spec: spec(&d, "a"),
        move_here: false,
    })
    .unwrap();
    session(&d, &mut c, "a", &["hello dashboard"]);
    let lines = c
        .call::<AgentLogs>(&LogsParams {
            name: "a".into(),
            follow: false,
            tail: Some(200),
        })
        .unwrap()
        .lines;
    let text = lines.join("\n");
    assert!(text.contains("echo: hello dashboard"), "{text}");
    assert!(text.contains("-- session"), "{text}");
    assert!(!d.home.0.join("transcripts/a/session.log").exists());
}

/// Transcripts stay under the agent's size cap after several sessions.
#[test]
fn transcript_size_cap_prunes_old_sessions() {
    let d = TestDaemon::with_fake("");
    let mut c = d.client();
    let mut s = spec(&d, "a");
    s.transcript_max_mb = 1;
    s.transcript_keep_days = 0;
    c.call::<AgentCreate>(&CreateParams {
        spec: s,
        move_here: false,
    })
    .unwrap();
    for i in 0..3 {
        session(&d, &mut c, "a", &[&format!("cap {i}")]);
    }
    let listed = list(&mut c, "a");
    assert!(!listed.is_empty());
    let bytes: u64 = listed.iter().map(|t| t.size).sum();
    assert!(bytes <= 1024 * 1024 + 64 * 1024, "{bytes} {listed:?}");
}
