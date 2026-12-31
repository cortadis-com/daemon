//! Human output for daemon commands: aligned tables in the CLI's palette (src/ui.rs).
//! Cells are padded before they are painted, so columns line up with colors on.

use super::DAEMON;
use crate::ui;
use anstyle::Style;
use cortadis_daemon_protocol::agent::{AgentInfo, AgentState, Directory, FIELDS, Limits};
use cortadis_daemon_protocol::decision::{Decision, DecisionKind};
use cortadis_daemon_protocol::events::OutputStream;
use cortadis_daemon_protocol::harness::{HarnessInfo, HarnessProtocol, VersionSupport};
use cortadis_daemon_protocol::transcript::{Entry, Record, TranscriptInfo};
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

pub struct Table {
    head: Vec<&'static str>,
    rows: Vec<Vec<(String, Style)>>,
}

impl Table {
    pub fn new(head: &[&'static str]) -> Self {
        Self {
            head: head.to_vec(),
            rows: Vec::new(),
        }
    }

    pub fn row(&mut self, cells: Vec<(String, Style)>) {
        self.rows.push(cells);
    }

    pub fn render(&self) -> Vec<String> {
        let n = self.head.len();
        let mut widths: Vec<usize> = self.head.iter().map(|h| h.width()).collect();
        for r in &self.rows {
            for (i, (c, _)) in r.iter().enumerate().take(n) {
                widths[i] = widths[i].max(c.width());
            }
        }
        let line = |cells: Vec<(String, Style)>| {
            let mut out = String::new();
            for (i, (c, style)) in cells.into_iter().enumerate() {
                let last = i + 1 == n;
                let pad = if last {
                    String::new()
                } else {
                    " ".repeat(widths[i].saturating_sub(c.width()) + 2)
                };
                out.push_str(&ui::paint(style, &c));
                out.push_str(&pad);
            }
            out.trim_end().to_string()
        };
        let mut out = vec![line(
            self.head
                .iter()
                .map(|h| (h.to_string(), ui::MUTED))
                .collect(),
        )];
        for r in &self.rows {
            out.push(line(r.clone()));
        }
        out
    }

    pub fn print(&self) {
        for l in self.render() {
            crate::out!("{l}");
        }
    }
}

pub fn plain(s: impl Into<String>) -> (String, Style) {
    (s.into(), Style::new())
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 45s, 3m, 2h, 5d.
pub fn ago(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

pub fn state_style(s: AgentState) -> Style {
    match s {
        AgentState::Running => ui::OK,
        AgentState::Queued | AgentState::Paused => ui::WARN,
        AgentState::Exited => ui::ERR,
        AgentState::Created | AgentState::Stopped => ui::MUTED,
    }
}

pub fn state_name(s: AgentState) -> &'static str {
    match s {
        AgentState::Created => "created",
        AgentState::Queued => "queued",
        AgentState::Running => "running",
        AgentState::Stopped => "stopped",
        AgentState::Exited => "exited",
        AgentState::Paused => "paused",
    }
}

/// `2 cpu, 4G, 1h` or `-`.
pub fn limits(l: &Limits) -> String {
    let mut parts = Vec::new();
    if l.cpus > 0.0 {
        parts.push(format!("{} cpu", l.cpus));
    }
    if l.memory_mb > 0 {
        parts.push(if l.memory_mb.is_multiple_of(1024) {
            format!("{}G", l.memory_mb / 1024)
        } else {
            format!("{}M", l.memory_mb)
        });
    }
    if l.wall_time_secs > 0 {
        parts.push(ago(l.wall_time_secs));
    }
    if parts.is_empty() {
        "-".into()
    } else {
        parts.join(", ")
    }
}

/// "up 3m", "up 3m, busy", "paused: <why>", "exited 2h ago (code 1)", "-".
pub fn status(a: &AgentInfo) -> String {
    let now = now();
    if let Some(s) = &a.session {
        let mut out = format!("up {}", ago(now.saturating_sub(s.started_at)));
        if s.busy {
            out.push_str(", busy");
        }
        if s.queued_prompts > 0 {
            out.push_str(&format!(", {} queued", s.queued_prompts));
        }
        return out;
    }
    if a.state == AgentState::Paused {
        return match &a.paused {
            Some(why) => format!("paused: {why}"),
            None => "paused".into(),
        };
    }
    if let Some(e) = &a.last_exit {
        let reason = serde_json::to_value(e.reason)
            .ok()
            .and_then(|v| v.as_str().map(|r| r.replace('_', " ")))
            .unwrap_or_default();
        let mut s = format!("{reason} {} ago", ago(now.saturating_sub(e.at)));
        if let Some(c) = e.code {
            s.push_str(&format!(" (code {c})"));
        } else if let Some(sig) = e.signal {
            s.push_str(&format!(" (signal {sig})"));
        }
        return s;
    }
    "-".into()
}

/// Account and link, above `ps` and on `daemon status`.
pub fn account_header(s: &cortadis_daemon_protocol::daemon::DaemonStatus) {
    use cortadis_daemon_protocol::daemon::LinkState;
    let line = match (&s.account, s.link.state) {
        (_, LinkState::SignedOut) => s.link.signed_out_message(),
        (Some(a), state) => format!("{} · {}", a.line(), link_word(state)),
        (None, state) => link_word(state).to_string(),
    };
    let style = match s.link.state {
        LinkState::Connected => ui::OK,
        LinkState::SignedOut => ui::ERR,
        LinkState::Reconnecting => ui::WARN,
        LinkState::Offline => ui::MUTED,
    };
    crate::out!("{}", ui::paint(style, line));
}

fn link_word(state: cortadis_daemon_protocol::daemon::LinkState) -> &'static str {
    match state {
        cortadis_daemon_protocol::daemon::LinkState::Connected => "connected",
        cortadis_daemon_protocol::daemon::LinkState::Reconnecting => "reconnecting",
        cortadis_daemon_protocol::daemon::LinkState::Offline => "offline",
        cortadis_daemon_protocol::daemon::LinkState::SignedOut => "signed out",
    }
}

pub fn ps(agents: &[AgentInfo], all: bool) {
    if agents.is_empty() {
        let msg = if all {
            format!(
                "No agents yet. Create one with {}.",
                ui::cmd("cortadis agent create NAME --harness claude-code")
            )
        } else {
            format!(
                "Nothing running. {} lists every agent.",
                ui::cmd("cortadis ps -a")
            )
        };
        crate::out!("{}", ui::info(msg));
        return;
    }
    let mut t = Table::new(&[
        "NAME",
        "STATE",
        "HARNESS",
        "ISOLATION",
        "LIMITS",
        "STATUS",
        "ROOMS",
        "DIR",
    ]);
    for a in agents {
        let workdir = a
            .session
            .as_ref()
            .map_or(a.spec.dir.as_str(), |s| s.workdir.as_str());
        let mut state = state_name(a.state).to_string();
        if a.shells > 0 {
            state.push_str(&format!(" +{} shell", a.shells));
        }
        t.row(vec![
            (a.spec.name.clone(), ui::STRONG),
            (state, state_style(a.state)),
            plain(&a.spec.harness),
            (
                a.spec.isolation.to_string(),
                if a.spec.isolation.as_str() == "none" {
                    ui::WARN
                } else {
                    Style::new()
                },
            ),
            plain(limits(&a.spec.limits)),
            (status(a), ui::MUTED),
            (
                if a.spec.rooms.is_empty() {
                    "-".into()
                } else {
                    a.spec.rooms.join(",")
                },
                ui::ROOM,
            ),
            (workdir.to_string(), ui::MUTED),
        ]);
    }
    t.print();
}

/// `agent ls`: every Cortadis agent of yours, where it runs.
pub fn directory(dir: &Directory) {
    if let Some(e) = &dir.error {
        crate::out!(
            "{}",
            ui::muted(format!("Cortadis: {e}; showing this machine's agents only"))
        );
    }
    if dir.agents.is_empty() {
        crate::out!(
            "{}",
            ui::info(format!(
                "No agents yet. Create one with {}.",
                ui::cmd("cortadis agent create NAME --harness claude-code")
            ))
        );
        return;
    }
    let mut t = Table::new(&["NAME", "HANDLE", "WHERE", "HARNESS", "STATE", "ROOMS"]);
    for e in dir.agents.iter() {
        let handle = e
            .cortadis
            .as_ref()
            .map_or("-".to_string(), |c| c.handle.clone());
        let (place, place_style) = match e.place() {
            "here" => ("this machine".to_string(), ui::OK),
            "elsewhere" => (
                format!("on {}", e.machine.as_deref().unwrap_or("?")),
                ui::MUTED,
            ),
            _ => ("Cortadis only".to_string(), ui::MUTED),
        };
        let (harness, state, state_st, rooms) = match &e.local {
            Some(a) => (
                a.spec.harness.clone(),
                state_name(a.state).to_string(),
                state_style(a.state),
                if a.spec.rooms.is_empty() {
                    "-".into()
                } else {
                    a.spec.rooms.join(",")
                },
            ),
            None => (
                "-".into(),
                if e.attached {
                    "online".into()
                } else {
                    "-".into()
                },
                ui::MUTED,
                "-".into(),
            ),
        };
        t.row(vec![
            (
                e.name.clone(),
                if e.local.is_some() {
                    ui::STRONG
                } else {
                    ui::MUTED
                },
            ),
            (handle, ui::AGENT),
            (place, place_style),
            plain(harness),
            (state, state_st),
            (rooms, ui::ROOM),
        ]);
    }
    t.print();
}

fn show(v: &Value) -> String {
    match v {
        Value::String(s) if s.is_empty() => "-".into(),
        Value::String(s) => s.clone(),
        Value::Array(a) if a.is_empty() => "-".into(),
        Value::Array(a) => a
            .iter()
            .map(|x| match x {
                Value::Object(o) => {
                    let p = o.get("path").and_then(Value::as_str).unwrap_or_default();
                    if o.get("read_only").and_then(Value::as_bool).unwrap_or(false) {
                        format!("{p}:ro")
                    } else {
                        p.to_string()
                    }
                }
                other => show(other),
            })
            .collect::<Vec<_>>()
            .join(", "),
        Value::Object(o) if o.is_empty() => "-".into(),
        Value::Object(o) => o
            .iter()
            .map(|(k, v)| format!("{k}={}", show(v)))
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    }
}

/// `agent inspect`: a header line, then every spec field by its flag.
pub fn inspect(a: &AgentInfo) {
    let mut head = format!(
        "{} {}  {}",
        ui::paint(ui::STRONG, &a.spec.name),
        ui::paint(state_style(a.state), state_name(a.state)),
        ui::muted(format!("machine {}", a.machine))
    );
    if let Some(s) = &a.session {
        head.push_str(&ui::muted(format!(
            ", session {}, pid {}, {}",
            s.id,
            s.pid,
            status(a)
        )));
    } else if a.last_exit.is_some() {
        head.push_str(&ui::muted(format!(", last exit {}", status(a))));
    }
    if a.restarts > 0 {
        head.push_str(&ui::muted(format!(", {} restarts", a.restarts)));
    }
    crate::out!("{head}");
    match &a.cortadis {
        Some(c) => crate::out!(
            "  {} {}  {}",
            ui::muted("cortadis:"),
            ui::paint(ui::AGENT, &c.handle),
            ui::muted(&c.id)
        ),
        None => crate::out!(
            "  {} {}",
            ui::muted("cortadis:"),
            ui::paint(
                ui::WARN,
                "not linked yet (the daemon links it once you are signed in)"
            )
        ),
    }
    if let Some(why) = &a.paused {
        crate::out!("  {} {why}", ui::paint(ui::WARN, "paused:"));
        crate::out!(
            "  {}",
            ui::muted(format!(
                "`cortadis harness ls` shows the supported versions; `cortadis run {}` checks again",
                a.spec.name
            ))
        );
    }
    if let Some(s) = &a.session {
        let mut bits = Vec::new();
        if let Some(v) = &s.harness_version {
            bits.push(v.clone());
        }
        if let Some(m) = &s.mode {
            bits.push(format!("mode {m}"));
        }
        if let Some(sid) = &s.harness_session {
            bits.push(format!(
                "session {sid}{}",
                if s.resumed { " (resumed)" } else { "" }
            ));
        }
        if s.busy {
            bits.push("turn running".into());
        }
        if s.queued_prompts > 0 {
            bits.push(format!("{} prompts queued", s.queued_prompts));
        }
        if let Some(u) = &s.usage {
            bits.push(usage(u));
        }
        if !bits.is_empty() {
            crate::out!("  {}", ui::muted(bits.join(", ")));
        }
    }
    let width = FIELDS.iter().map(|f| f.flag.len()).max().unwrap_or(0);
    for f in FIELDS {
        if f.path == "name" {
            continue;
        }
        let v = a.spec.field(f.path).map(|v| show(&v)).unwrap_or_default();
        crate::out!("  {}  {}", ui::muted(format!("{:<width$}", f.flag)), v);
    }
    if let Some(s) = &a.session
        && s.workdir != a.spec.dir
    {
        crate::out!(
            "  {}  {}",
            ui::muted(format!("{:<width$}", "workdir")),
            s.workdir
        );
    }
}

/// `context 30k/1M, $0.21, 3 turns`.
pub fn usage(u: &cortadis_daemon_protocol::harness::Usage) -> String {
    let k = |n: u64| {
        if n >= 1_000_000 {
            format!("{}M", n / 1_000_000)
        } else if n >= 1000 {
            format!("{}k", n / 1000)
        } else {
            n.to_string()
        }
    };
    let mut parts = Vec::new();
    if let (Some(used), Some(size)) = (u.context_used, u.context_size) {
        parts.push(format!("context {}/{}", k(used), k(size)));
    }
    if let Some(c) = u.cost {
        match u.currency.as_deref() {
            Some("USD") | None => parts.push(format!("${c:.2}")),
            Some(cur) => parts.push(format!("{c:.2} {cur}")),
        }
    }
    parts.push(format!(
        "{} turn{}",
        u.turns,
        if u.turns == 1 { "" } else { "s" }
    ));
    parts.join(", ")
}

fn kind_word<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(|s| s.replace('_', " ")))
        .unwrap_or_default()
}

/// `cortadis decisions`: one block per decision: who asks what, the detail, the options.
pub fn decisions(list: &[Decision]) {
    if list.is_empty() {
        crate::out!("{}", ui::info("No decisions waiting."));
        return;
    }
    let now = now();
    for (i, d) in list.iter().enumerate() {
        if i > 0 {
            crate::out!();
        }
        let mut head = format!(
            "{}  {}  {}  {}",
            ui::paint(ui::STRONG, &d.id),
            ui::paint(ui::AGENT, &d.agent),
            kind_word(&d.kind),
            ui::muted(format!("{} ago", ago(now.saturating_sub(d.asked_at))))
        );
        if let Some(room) = &d.context.room {
            head.push_str(&format!("  {}", ui::paint(ui::ROOM, room)));
        }
        if let Some(by) = &d.context.requested_by {
            head.push_str(&ui::muted(format!("  for {by}")));
        }
        if let Some(dl) = d.deadline {
            head.push_str(&ui::muted(format!(
                "  times out in {}",
                ago(dl.saturating_sub(now))
            )));
        }
        crate::out!("{head}");
        for l in d.prompt.lines() {
            crate::out!("  {l}");
        }
        match (&d.context.detail, d.kind) {
            // A plan is what is being decided: all of it.
            (Some(detail), DecisionKind::Plan) => {
                for l in detail.lines() {
                    crate::out!("  | {l}");
                }
            }
            (Some(detail), _) => {
                let one: String = detail
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(200)
                    .collect();
                crate::out!("  {}", ui::muted(one));
            }
            (None, _) => {}
        }
        let width = d
            .options
            .iter()
            .map(|o| o.id.width())
            .max()
            .unwrap_or(0)
            .max(if d.allow_text { "--text".len() } else { 0 });
        for o in &d.options {
            let rec = d.recommended.as_deref() == Some(o.id.as_str());
            let mut line = format!(
                "  {}  {}",
                ui::paint(ui::CMD, format!("{:<width$}", o.id)),
                o.label
            );
            if let Some(desc) = &o.description
                && desc != &o.label
            {
                line.push_str(&ui::muted(format!("  ({desc})")));
            }
            if rec {
                line.push_str(&format!("  {}", ui::paint(ui::OK, "recommended")));
            }
            crate::out!("{line}");
        }
        if d.allow_text {
            let what = if d.kind == DecisionKind::Plan {
                "the changes to make (with changes, or alone)"
            } else {
                "or answer in your own words"
            };
            crate::out!(
                "  {}  {}",
                ui::paint(ui::CMD, format!("{:<width$}", "--text")),
                ui::muted(what)
            );
        }
    }
    crate::out!();
    crate::out!(
        "{}",
        ui::info(format!(
            "Answer with {}, or {} / {}.",
            ui::cmd("cortadis decide ID OPTION"),
            ui::cmd("cortadis approve ID"),
            ui::cmd("cortadis deny ID")
        ))
    );
}

/// One word for where a harness stands: ready, disabled, no adapter, ...
pub fn harness_state(h: &HarnessInfo) -> (&'static str, Style) {
    if !h.enabled {
        return ("disabled", ui::MUTED);
    }
    if h.protocol == HarnessProtocol::None {
        return ("no adapter", ui::MUTED);
    }
    if !h.ready {
        return if h.installed {
            ("needs adapter", ui::WARN)
        } else {
            ("not installed", ui::MUTED)
        };
    }
    match h.support {
        VersionSupport::TooNew => ("too new", ui::WARN),
        VersionSupport::TooOld => ("too old", ui::WARN),
        _ if h.signed_in == Some(false) => ("signed out", ui::WARN),
        _ => ("ready", ui::OK),
    }
}

/// Whether sandboxed agents of a harness have a sign-in token: `stored`, `none`, or `-`
/// when the harness takes none from the daemon.
fn token_cell(h: &HarnessInfo) -> (String, Style) {
    match (&h.token_env, h.token_stored) {
        (None, _) => ("-".into(), Style::new()),
        (Some(_), true) => ("stored".into(), ui::OK),
        (Some(_), false) => (
            "none".into(),
            if h.ready && h.enabled {
                ui::WARN
            } else {
                ui::MUTED
            },
        ),
    }
}

/// `cortadis harness ls`.
pub fn harnesses(list: &[HarnessInfo], probed: bool) {
    let mut t = Table::new(&[
        "HARNESS",
        "STATE",
        "CLI",
        "ACP ADAPTER",
        "SUPPORTED",
        "SIGNED IN",
        "TOKEN",
    ]);
    for h in list {
        let (state, style) = harness_state(h);
        let cli = match (&h.cli_version, h.installed) {
            (Some(v), _) => v.clone(),
            (None, true) => "installed".into(),
            (None, false) => "-".into(),
        };
        // The command's file name: configured commands can be long paths.
        let cmd = h
            .command
            .first()
            .map(|c| c.rsplit('/').next().unwrap_or(c))
            .unwrap_or("");
        let adapter = match (h.protocol, h.ready, &h.version) {
            (HarnessProtocol::None, ..) => "-".to_string(),
            (_, true, Some(v)) => format!("{cmd} {v}"),
            (_, true, None) => cmd.to_string(),
            (_, false, _) => "missing".into(),
        };
        let supported = match h.support {
            VersionSupport::Supported => "yes".to_string(),
            VersionSupport::TooNew => format!(
                "no, needs {}",
                h.supported_versions.as_deref().unwrap_or("?")
            ),
            VersionSupport::TooOld => format!(
                "no, needs {}",
                h.supported_versions.as_deref().unwrap_or("?")
            ),
            VersionSupport::Unknown => "-".into(),
        };
        let signed_in = match h.signed_in {
            Some(true) => "yes",
            Some(false) => "no",
            None if probed && h.ready => "?",
            None => "-",
        };
        t.row(vec![
            (h.name.clone(), ui::STRONG),
            (state.to_string(), style),
            plain(cli),
            (
                adapter,
                if h.ready || h.protocol == HarnessProtocol::None {
                    Style::new()
                } else {
                    ui::MUTED
                },
            ),
            (
                supported,
                if matches!(h.support, VersionSupport::TooNew | VersionSupport::TooOld) {
                    ui::WARN
                } else {
                    Style::new()
                },
            ),
            plain(signed_in),
            token_cell(h),
        ]);
    }
    t.print();
    // How to get the ones worth fixing going: installed CLIs without their adapter,
    // versions outside the matrix, probe notes.
    let mut hints = Vec::new();
    for h in list.iter().filter(|h| h.enabled) {
        if h.installed && !h.ready && h.protocol == HarnessProtocol::Acp {
            let how = h
                .install_hint
                .clone()
                .unwrap_or_else(|| h.install_url.clone());
            hints.push(format!(
                "{}: install its ACP adapter: {}",
                h.name,
                ui::cmd(&how)
            ));
        } else if matches!(h.support, VersionSupport::TooNew | VersionSupport::TooOld) {
            hints.push(format!(
                "{}: {} is outside {}; agents on it pause until it is {}",
                h.name,
                h.version.as_deref().unwrap_or("?"),
                h.supported_versions.as_deref().unwrap_or("?"),
                if h.support == VersionSupport::TooOld {
                    "updated".to_string()
                } else {
                    format!("supported (upgrade {DAEMON})")
                }
            ));
        } else if let Some(note) = &h.note
            && h.ready
        {
            hints.push(format!("{}: {note}", h.name));
        }
        if h.ready && h.token_env.is_some() && !h.token_stored {
            hints.push(format!(
                "{}: sandboxed agents need a sign-in token: {}",
                h.name,
                ui::cmd(&format!("cortadis harness login {}", h.name))
            ));
        }
    }
    for h in hints {
        crate::out!("{}", ui::info(h));
    }
    if !probed {
        crate::out!(
            "{}",
            ui::muted(format!(
                "{} also starts each ready harness to check its sign-in.",
                "cortadis harness ls --probe"
            ))
        );
    }
}

/// 812B, 4.1K, 3.2M.
pub fn bytes(n: u64) -> String {
    match n {
        n if n < 1024 => format!("{n}B"),
        n if n < 1024 * 1024 => format!("{:.1}K", n as f64 / 1024.0),
        n => format!("{:.1}M", n as f64 / (1024.0 * 1024.0)),
    }
}

pub fn transcripts(agent: &str, list: &[TranscriptInfo]) {
    if list.is_empty() {
        crate::out!(
            "{}",
            ui::info(format!(
                "No transcripts for {agent} yet; one is kept for every session."
            ))
        );
        return;
    }
    let now = now();
    let mut t = Table::new(&[
        "ID", "SESSION", "STARTED", "LASTED", "TURNS", "SIZE", "STATE",
    ]);
    for x in list {
        let lasted = match (x.active, x.ended_at) {
            (true, _) => ago(now.saturating_sub(x.started_at)),
            (false, Some(e)) => ago(e.saturating_sub(x.started_at)),
            (false, None) => "-".into(),
        };
        let state = if x.active {
            ("running", ui::OK)
        } else if x.synced {
            ("synced", ui::MUTED)
        } else {
            ("local", ui::MUTED)
        };
        t.row(vec![
            (x.id.clone(), ui::STRONG),
            plain(x.session.to_string()),
            plain(format!("{} ago", ago(now.saturating_sub(x.started_at)))),
            plain(lasted),
            plain(x.turns.to_string()),
            plain(bytes(x.size)),
            (state.0.to_string(), state.1),
        ]);
    }
    t.print();
    crate::out!();
    crate::out!(
        "{}",
        ui::info(format!(
            "Read one with {}.",
            ui::cmd(&format!("cortadis transcript {agent} ID [--export md]"))
        ))
    );
}

/// A transcript as lines: prompts, replies, tools, decisions, turn ends.
pub fn transcript(agent: &str, info: &TranscriptInfo, records: &[Record]) {
    let mut head = format!(
        "{}  session {}  {}",
        ui::paint(ui::AGENT, agent),
        info.session,
        ui::paint(ui::STRONG, &info.id)
    );
    if !info.harness.is_empty() {
        head.push_str(&ui::muted(format!("  {}", info.harness)));
    }
    head.push_str(&ui::muted(format!(
        "  {} turns, {}",
        info.turns,
        bytes(info.size)
    )));
    crate::out!("{head}");
    for r in records {
        for l in transcript_lines(&r.entry) {
            crate::out!("{l}");
        }
    }
}

fn transcript_lines(e: &Entry) -> Vec<String> {
    match e {
        Entry::Start { pid, .. } => vec![ui::muted(format!("-- session started (pid {pid})"))],
        Entry::Prompt {
            text,
            origin,
            requested_by,
        } => {
            let who = requested_by.clone().unwrap_or_else(|| origin.to_string());
            let mut v = vec![
                String::new(),
                format!(
                    "{} {}",
                    ui::paint(ui::CMD, ">"),
                    ui::muted(format!("from {who}"))
                ),
            ];
            v.extend(
                text.lines()
                    .map(|l| format!("{} {l}", ui::paint(ui::CMD, ">"))),
            );
            v
        }
        Entry::Output { stream, text } => vec![match stream {
            OutputStream::Agent => text.clone(),
            OutputStream::Thought | OutputStream::Usage | OutputStream::Daemon => ui::muted(text),
            OutputStream::Plan => format!("{} {text}", ui::muted("plan")),
            OutputStream::Tool => format!("{} {text}", ui::paint(ui::CMD, "tool")),
            OutputStream::Stderr => ui::muted(text),
            OutputStream::Stdout => text.clone(),
        }],
        Entry::Tool {
            id,
            title,
            kind,
            status,
        } => {
            let mut s = format!(
                "{} {}",
                ui::paint(ui::CMD, "tool"),
                title.as_deref().unwrap_or(id)
            );
            if let Some(k) = kind {
                s.push_str(&ui::muted(format!(" [{k}]")));
            }
            if let Some(st) = status {
                s.push_str(&format!(" {st}"));
            }
            vec![s]
        }
        Entry::Decision {
            id,
            kind,
            prompt,
            options,
        } => {
            vec![format!(
                "{} {} ({kind}): {prompt} {}",
                ui::paint(ui::WARN, "?"),
                ui::paint(ui::STRONG, id),
                ui::muted(format!("[{}]", options.join(" / ")))
            )]
        }
        Entry::Answer {
            id,
            option,
            text,
            by,
            via,
        } => {
            let what = option.as_deref().or(text.as_deref()).unwrap_or("none");
            vec![format!(
                "{} {id}: {what} {}",
                ui::paint(ui::OK, "="),
                ui::muted(format!("by {by} via {via}"))
            )]
        }
        Entry::TurnEnded {
            stop_reason,
            usage: used,
        } => {
            let u = used
                .as_ref()
                .map(|u| format!(", {}", usage(u)))
                .unwrap_or_default();
            vec![ui::muted(format!("-- turn ended: {stop_reason}{u}"))]
        }
        Entry::End {
            reason,
            code,
            signal,
        } => {
            let mut s = format!("-- session ended: {reason}");
            if let Some(c) = code {
                s.push_str(&format!(", status {c}"));
            }
            if let Some(sg) = signal {
                s.push_str(&format!(", signal {sg}"));
            }
            vec![String::new(), ui::muted(s)]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_line_up() {
        let mut t = Table::new(&["NAME", "STATE"]);
        t.row(vec![plain("reviewer"), plain("running")]);
        t.row(vec![plain("a"), plain("stopped")]);
        let mut buf = anstream::StripStream::new(Vec::new());
        use std::io::Write;
        for l in t.render() {
            writeln!(buf, "{l}").unwrap();
        }
        let text = String::from_utf8(buf.into_inner()).unwrap();
        assert_eq!(
            text,
            "NAME      STATE\nreviewer  running\na         stopped\n"
        );
    }

    #[test]
    fn limits_text() {
        assert_eq!(limits(&Limits::default()), "-");
        assert_eq!(
            limits(&Limits {
                cpus: 2.0,
                memory_mb: 4096,
                wall_time_secs: 3600
            }),
            "2 cpu, 4G, 1h"
        );
    }
}
