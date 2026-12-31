//! `cortadis daemon status | logs | restart | doctor | install | uninstall` (and the
//! report placeholder until #374 lands).

use super::DAEMON;
use super::conn::Conn;
use super::fail::{self, Failure};
use super::view;
use crate::{Ctx, ui};
use cortadis_daemon_protocol::agent::ListParams;
use cortadis_daemon_protocol::methods;
use cortadis_daemon_protocol::paths::Paths;
use cortadis_daemon_protocol::service::{InstallParams, ServiceStatus};
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub fn status(ctx: &Ctx, paths: &Paths) -> Result<(), Failure> {
    let mut c = Conn::open(&paths.socket)?;
    let s = c.call::<methods::DaemonStatus>(&(), None)?;
    if ctx.json {
        crate::out!("{}", serde_json::to_string_pretty(&s).unwrap_or_default());
        if s.link.state == cortadis_daemon_protocol::daemon::LinkState::SignedOut {
            return Err(Failure::new(
                "NOT_SIGNED_IN",
                fail::exit::SIGNED_OUT,
                s.link.signed_out_message(),
            ));
        }
        return Ok(());
    }
    crate::out!(
        "{}",
        ui::ok(format!(
            "{DAEMON} {} running  {}",
            s.version,
            ui::muted(format!(
                "pid {}, up {}, protocol {}",
                s.pid,
                view::ago(s.uptime_secs),
                s.protocol_version
            ))
        ))
    );
    let account = match (&s.account, s.link.state) {
        (_, cortadis_daemon_protocol::daemon::LinkState::SignedOut) => s.link.signed_out_message(),
        (Some(a), _) => format!("{}  {}", a.line(), link_word(s.link.state)),
        (None, state) => link_word(state).to_string(),
    };
    let rows = [
        ("account", account),
        ("machine", s.machine.clone()),
        (
            "agents",
            format!(
                "{} running, {} queued, {} total (at most {} running)",
                s.agents_running, s.agents_queued, s.agents_total, s.max_running
            ),
        ),
        ("socket", s.socket.clone()),
        ("config", s.config_dir.clone()),
        ("keychain", s.keychain.clone()),
    ];
    for (k, v) in rows {
        crate::out!("  {}  {v}", ui::muted(format!("{k:<8}")));
    }
    if s.link.state == cortadis_daemon_protocol::daemon::LinkState::SignedOut {
        return Err(Failure::new(
            "NOT_SIGNED_IN",
            fail::exit::SIGNED_OUT,
            s.link.signed_out_message(),
        ));
    }
    Ok(())
}

fn link_word(state: cortadis_daemon_protocol::daemon::LinkState) -> &'static str {
    match state {
        cortadis_daemon_protocol::daemon::LinkState::Connected => "connected",
        cortadis_daemon_protocol::daemon::LinkState::Reconnecting => "reconnecting",
        cortadis_daemon_protocol::daemon::LinkState::Offline => "offline",
        cortadis_daemon_protocol::daemon::LinkState::SignedOut => "signed out",
    }
}

fn log_file(paths: &Paths) -> PathBuf {
    paths.logs_dir().join("daemon.log")
}

fn human_log(line: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return line.to_string();
    };
    let s = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let level = s("level");
    let style = match level.as_str() {
        "error" => ui::ERR,
        "warn" => ui::WARN,
        _ => ui::MUTED,
    };
    format!(
        "{} {} {}",
        ui::muted(s("ts")),
        ui::paint(style, format!("{level:<5}")),
        s("msg")
    )
}

/// `cortadis daemon logs [-f] [-n N]`: the daemon's own log (`logs/daemon.log`).
pub fn logs(ctx: &Ctx, paths: &Paths, follow: bool, tail: usize) -> Result<(), Failure> {
    let path = log_file(paths);
    let mut file = std::fs::File::open(&path).map_err(|e| {
        Failure::new(
            "NOT_FOUND",
            fail::exit::NOT_FOUND,
            format!("{}: {e}", path.display()),
        )
        .hint(format!(
            "the daemon writes it once it has started; start it with `{DAEMON}`"
        ))
    })?;
    let mut text = String::new();
    let _ = file.read_to_string(&mut text);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(tail);
    let shown = &lines[start..];
    if ctx.json && !follow {
        let records: Vec<Value> = shown
            .iter()
            .map(|l| serde_json::from_str(l).unwrap_or_else(|_| json!({ "msg": l })))
            .collect();
        crate::out!(
            "{}",
            serde_json::to_string_pretty(&records).unwrap_or_default()
        );
        return Ok(());
    }
    let emit = |l: &str| {
        if ctx.json {
            crate::out!("{l}");
        } else {
            crate::out!("{}", human_log(l));
        }
    };
    for l in shown {
        emit(l);
    }
    if !follow {
        return Ok(());
    }
    let mut pos = text.len() as u64;
    let mut partial = String::new();
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if len < pos {
            // Rotated: start the new file from the top.
            if let Ok(f) = std::fs::File::open(&path) {
                file = f;
            }
            pos = 0;
        }
        if len == pos {
            continue;
        }
        let _ = file.seek(SeekFrom::Start(pos));
        let mut reader = std::io::BufReader::new(&file);
        let mut buf = String::new();
        while let Ok(n) = reader.read_line(&mut buf) {
            if n == 0 {
                break;
            }
            pos += n as u64;
            if buf.ends_with('\n') {
                partial.push_str(buf.trim_end_matches('\n'));
                emit(&partial);
                partial.clear();
            } else {
                partial.push_str(&buf);
            }
            buf.clear();
        }
    }
}

fn which(cmd: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(cmd))
        .find(|p| p.is_file())
}

fn daemon_version() -> Option<String> {
    let bin = which(DAEMON)?;
    let out = std::process::Command::new(bin)
        .arg("--version")
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn connectable(socket: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok()
}

/// `cortadis daemon restart`: stop the running daemon (SIGTERM, then wait), start
/// `cortadisd` in the background, and wait until it answers. Starts it if it wasn't running.
pub fn restart(ctx: &Ctx, paths: &Paths) -> Result<(), Failure> {
    let bin = which(DAEMON).ok_or_else(|| {
        Failure::new(
            "NOT_INSTALLED",
            fail::exit::UNAVAILABLE,
            format!("{DAEMON} is not on your PATH"),
        )
        .hint("install it from https://github.com/cortadis-com/daemon")
    })?;
    if let Ok(mut c) = Conn::open(&paths.socket) {
        let s = c.call::<methods::DaemonStatus>(&(), None)?;
        drop(c);
        if !ctx.json {
            crate::err!(
                "{}",
                ui::info(format!("Stopping {DAEMON} (pid {})...", s.pid))
            );
        }
        // SAFETY: plain kill(2) on the daemon's pid.
        unsafe {
            libc::kill(s.pid as libc::pid_t, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while connectable(&paths.socket) {
            if Instant::now() > deadline {
                return Err(Failure::new(
                    "TIMEOUT",
                    fail::exit::ERROR,
                    format!("{DAEMON} (pid {}) did not stop within 30s", s.pid),
                )
                .hint(format!(
                    "check `cortadis daemon logs`, or stop it with `kill {}`",
                    s.pid
                )));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let mut cmd = std::process::Command::new(&bin);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if std::env::var_os("CORTADIS_HOME").is_none() {
        cmd.env("CORTADIS_HOME", &paths.root);
    }
    cmd.env("CORTADIS_SOCKET", &paths.socket);
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn().map_err(|e| {
        Failure::new(
            "START_FAILED",
            fail::exit::ERROR,
            format!("starting {}: {e}", bin.display()),
        )
    })?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(mut c) = Conn::open(&paths.socket) {
            let s = c.call::<methods::DaemonStatus>(&(), None)?;
            if ctx.json {
                crate::out!("{}", serde_json::to_string_pretty(&s).unwrap_or_default());
            } else {
                crate::out!(
                    "{}",
                    ui::ok(format!("{DAEMON} {} started (pid {})", s.version, s.pid))
                );
            }
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(Failure::new(
                "START_FAILED",
                fail::exit::DAEMON_NOT_RUNNING,
                format!("{DAEMON} did not come up within 10s"),
            )
            .hint(format!(
                "see why with `cortadis daemon logs`, or run `{DAEMON}` in a terminal"
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

enum ServiceOp {
    Install(Option<PathBuf>),
    Uninstall,
}

/// Run `cortadisd service install|uninstall` (for when no daemon is running): it prints
/// the service status as JSON.
fn service_by_binary(paths: &Paths, op: &ServiceOp) -> Result<ServiceStatus, Failure> {
    let bin = match op {
        ServiceOp::Install(Some(exe)) => exe.clone(),
        _ => which(DAEMON).ok_or_else(|| {
            Failure::new("NOT_INSTALLED", fail::exit::UNAVAILABLE, format!("the daemon is not running and {DAEMON} is not on your PATH"))
                .hint(format!("install {DAEMON} from https://github.com/cortadis-com/daemon, or pass its path with `--exe`"))
        })?,
    };
    let mut cmd = std::process::Command::new(&bin);
    cmd.arg("service");
    match op {
        ServiceOp::Install(exe) => {
            cmd.arg("install");
            if let Some(e) = exe {
                cmd.arg("--exe").arg(e);
            }
        }
        ServiceOp::Uninstall => {
            cmd.arg("uninstall");
        }
    }
    if std::env::var_os("CORTADIS_HOME").is_none() {
        cmd.env("CORTADIS_HOME", &paths.root);
    }
    cmd.env("CORTADIS_SOCKET", &paths.socket);
    let out = cmd.output().map_err(|e| {
        Failure::new(
            "START_FAILED",
            fail::exit::ERROR,
            format!("running {}: {e}", bin.display()),
        )
    })?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: Option<ServiceStatus> = serde_json::from_str(stdout.trim()).ok();
    match (out.status.success(), parsed) {
        (true, Some(s)) => Ok(s),
        (_, _) => {
            let err = String::from_utf8_lossy(&out.stderr);
            let msg = err
                .lines()
                .chain(stdout.lines())
                .find(|l| !l.trim().is_empty())
                .unwrap_or("no output")
                .trim()
                .to_string();
            Err(Failure::new("SERVICE_FAILED", fail::exit::SERVICE, format!("{} service: {msg}", bin.display()))
                .hint(format!("check that this {DAEMON} supports `service` (it needs daemon#10), and see the service log it names")))
        }
    }
}

fn service(ctx: &Ctx, paths: &Paths, op: ServiceOp) -> Result<(), Failure> {
    let (status, via) = match Conn::open(&paths.socket) {
        Ok(mut c) => {
            let s = match &op {
                ServiceOp::Install(exe) => c.call::<methods::ServiceInstall>(
                    &InstallParams {
                        exe: exe.as_ref().map(|e| e.display().to_string()),
                    },
                    None,
                )?,
                ServiceOp::Uninstall => {
                    c.call::<methods::ServiceUninstall>(&Default::default(), None)?
                }
            };
            (s, "daemon")
        }
        Err(f) if f.kind == "DAEMON_NOT_RUNNING" => (service_by_binary(paths, &op)?, "cortadisd"),
        Err(f) => return Err(f),
    };
    // A fresh install starts the daemon; give it a moment to answer.
    if matches!(op, ServiceOp::Install(_)) && via == "cortadisd" && status.running {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !connectable(&paths.socket) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if ctx.json {
        crate::out!(
            "{}",
            serde_json::to_string_pretty(&status).unwrap_or_default()
        );
        return Ok(());
    }
    print_service(
        &status,
        matches!(op, ServiceOp::Install(_)),
        connectable(&paths.socket),
    );
    Ok(())
}

fn print_service(s: &ServiceStatus, install: bool, answering: bool) {
    let what = format!("{} ({})", s.name, s.manager.as_str());
    if install {
        let state = match (s.running, s.pid) {
            (true, Some(pid)) => format!("running, pid {pid}"),
            (true, None) => "running".into(),
            (false, _) if answering => "loaded; the daemon is answering".into(),
            (false, _) => "loaded, not running yet".into(),
        };
        crate::out!(
            "{}",
            ui::ok(format!(
                "Installed the login service {what}  {}",
                ui::muted(state)
            ))
        );
    } else {
        crate::out!("{}", ui::ok(format!("Removed the login service {what}")));
    }
    let mut rows = vec![("unit", s.unit_path.clone()), ("log", s.log_path.clone())];
    if let Some(exe) = &s.exe {
        rows.insert(1, ("exe", exe.clone()));
    }
    for (k, v) in rows {
        crate::out!("  {}  {v}", ui::muted(format!("{k:<4}")));
    }
    if let Some(n) = &s.note {
        crate::out!("{}", ui::info(n));
    }
    if !install {
        crate::out!(
            "{}",
            ui::info(format!(
                "Run the daemon by hand with {}, or install the service again with {}.",
                ui::cmd(DAEMON),
                ui::cmd("cortadis daemon install")
            ))
        );
    }
}

/// `cortadis daemon install [--exe PATH]`: through the running daemon (`service.install`),
/// or `cortadisd service install` when none is running.
pub fn install(ctx: &Ctx, paths: &Paths, exe: Option<PathBuf>) -> Result<(), Failure> {
    let exe = match exe {
        Some(e) => Some(
            std::fs::canonicalize(&e)
                .map_err(|err| Failure::usage(format!("{}: {err}", e.display())))?,
        ),
        None => None,
    };
    service(ctx, paths, ServiceOp::Install(exe))
}

/// `cortadis daemon uninstall`.
pub fn uninstall(ctx: &Ctx, paths: &Paths) -> Result<(), Failure> {
    service(ctx, paths, ServiceOp::Uninstall)
}

#[derive(Serialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Serialize)]
struct Check {
    check: &'static str,
    level: Level,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
}

fn check(check: &'static str, level: Level, detail: impl Into<String>, fix: Option<&str>) -> Check {
    Check {
        check,
        level,
        detail: detail.into(),
        fix: fix.map(str::to_owned),
    }
}

/// The daemon's built-in harnesses and the command each runs (cortadisd's harness.rs).
const HARNESS_COMMANDS: &[(&str, &str)] = &[
    ("claude-code", "claude"),
    ("codex", "codex"),
    ("copilot", "copilot"),
    ("hermes", "hermes"),
    ("openclaw", "openclaw"),
    ("pi", "pi"),
    ("opencode", "opencode"),
    ("cursor", "cursor-agent"),
    ("gemini", "gemini"),
    ("grok", "grok"),
    ("kilo", "kilo"),
    ("openhands", "openhands"),
    ("cline", "cline"),
    ("aider", "aider"),
    ("qwen", "qwen"),
    ("crush", "crush"),
    ("letta", "letta"),
    ("auggie", "auggie"),
    ("amp", "amp"),
    ("droid", "droid"),
];

/// `cortadis daemon doctor`: binary, folder, socket, protocol, keychain, harnesses, log errors.
pub fn doctor(ctx: &Ctx, paths: &Paths) -> Result<(), Failure> {
    let mut checks = Vec::new();
    checks.push(match daemon_version() {
        Some(v) => check("cortadisd", Level::Ok, v, None),
        None => check(
            "cortadisd",
            Level::Warn,
            "not on your PATH (fine if a service starts it)",
            Some("install it from https://github.com/cortadis-com/daemon"),
        ),
    });

    checks.push(match std::fs::metadata(&paths.root) {
        Ok(m) => {
            use std::os::unix::fs::PermissionsExt;
            let mode = m.permissions().mode() & 0o777;
            if mode & 0o077 == 0 {
                check("folder", Level::Ok, paths.root.display().to_string(), None)
            } else {
                check(
                    "folder",
                    Level::Warn,
                    format!(
                        "{} is readable by others (mode {mode:o})",
                        paths.root.display()
                    ),
                    Some(&format!("chmod 700 {}", paths.root.display())),
                )
            }
        }
        Err(_) => check(
            "folder",
            Level::Warn,
            format!("{} does not exist yet", paths.root.display()),
            Some(&format!("start the daemon once: {DAEMON}")),
        ),
    });

    let conn = Conn::open(&paths.socket);
    match conn {
        Err(f) => {
            let fix = f.hint.clone();
            checks.push(Check {
                check: "daemon",
                level: Level::Fail,
                detail: f.message,
                fix,
            });
        }
        Ok(mut c) => {
            checks.push(check(
                "daemon",
                Level::Ok,
                format!(
                    "{DAEMON} {} answering on {} (protocol {})",
                    c.daemon_version, c.socket, c.protocol
                ),
                None,
            ));
            if let Ok(s) = c.call::<methods::DaemonStatus>(&(), None) {
                checks.push(if s.keychain == "os" {
                    check("keychain", Level::Ok, "tokens in the OS keychain", None)
                } else {
                    check(
                        "keychain",
                        Level::Warn,
                        format!(
                            "tokens kept in {} only; they are lost on restart",
                            s.keychain
                        ),
                        Some("unset CORTADIS_KEYCHAIN (defaults to os) and restart the daemon"),
                    )
                });
                checks.push(check(
                    "machine",
                    Level::Ok,
                    format!(
                        "{} ({} agents, at most {} running)",
                        s.machine, s.agents_total, s.max_running
                    ),
                    None,
                ));
            }
            if let Ok(agents) = c.call::<methods::AgentList>(&ListParams { all: true }, None) {
                let mut used: Vec<&str> = agents.iter().map(|a| a.spec.harness.as_str()).collect();
                used.sort();
                used.dedup();
                for h in used {
                    let Some((_, cmd)) = HARNESS_COMMANDS.iter().find(|(n, _)| *n == h) else {
                        checks.push(check(
                            "harness",
                            Level::Ok,
                            format!("{h}: custom (set in daemon.toml)"),
                            None,
                        ));
                        continue;
                    };
                    checks.push(match which(cmd) {
                        Some(p) => check("harness", Level::Ok, format!("{h}: {}", p.display()), None),
                        None => check("harness", Level::Fail, format!("{h}: `{cmd}` is not installed; its agents cannot run"), Some(&format!("install {h}, or move its agents with `cortadis agent update NAME --harness ...`"))),
                    });
                }
            }
        }
    }

    // Recent errors in the daemon's log.
    if let Ok(text) = std::fs::read_to_string(log_file(paths)) {
        let lines: Vec<&str> = text.lines().collect();
        let recent = &lines[lines.len().saturating_sub(500)..];
        let errors = recent
            .iter()
            .filter(|l| l.contains("\"level\":\"error\""))
            .count();
        checks.push(if errors == 0 {
            check("log", Level::Ok, "no recent errors", None)
        } else {
            check(
                "log",
                Level::Warn,
                format!("{errors} errors in the last {} lines", recent.len()),
                Some("cortadis daemon logs"),
            )
        });
    }

    let failed = checks.iter().any(|c| c.level == Level::Fail);
    if ctx.json {
        crate::out!(
            "{}",
            serde_json::to_string_pretty(&json!({ "ok": !failed, "checks": checks }))
                .unwrap_or_default()
        );
    } else {
        for c in &checks {
            let (mark, style) = match c.level {
                Level::Ok => (ui::sym::OK, ui::OK),
                Level::Warn => (ui::sym::WARN, ui::WARN),
                Level::Fail => (ui::sym::ERR, ui::ERR),
            };
            crate::out!("{} {:<12} {}", ui::paint(style, mark), c.check, c.detail);
            if let Some(fix) = &c.fix {
                crate::out!(
                    "  {:<12} {} {}",
                    "",
                    ui::muted("fix:"),
                    ui::paint(ui::CMD, fix)
                );
            }
        }
        crate::out!();
        crate::out!(
            "{}",
            if failed {
                ui::error("something above needs fixing")
            } else {
                ui::ok("ready")
            }
        );
    }
    if failed {
        return Err(Failure::exit_quietly(fail::exit::ERROR));
    }
    Ok(())
}
