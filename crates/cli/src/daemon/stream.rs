//! Streaming commands: `exec [-it]`, `logs -f` and `attach`.
//!
//! `exec` needs to read output and write input on the same connection at once (an exec
//! belongs to the connection that started it), so it uses its own split connection over
//! the protocol's envelope types instead of the blocking `Client`.

use super::conn::{self, Conn};
use super::fail::{self, Failure};
use crate::Ctx;
use cortadis_daemon_protocol::agent::{LogsParams, PromptParams};
use cortadis_daemon_protocol::base64;
use cortadis_daemon_protocol::client::ClientError;
use cortadis_daemon_protocol::events::{Event, EventNotification};
use cortadis_daemon_protocol::exec::{
    EXEC_EXIT, EXEC_OUTPUT, ExecExit, ExecInputParams, ExecOutput, ExecParams, ExecResizeParams,
    ExecStarted, ExecStream,
};
use cortadis_daemon_protocol::handshake::HelloParams;
use cortadis_daemon_protocol::methods::{self, Method};
use cortadis_daemon_protocol::rpc::{EVENT_NOTIFICATION, Id, Incoming, Notification, Request};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

/// A connection split into a writer (shared) and a reader (one thread).
struct Split {
    writer: Arc<Mutex<UnixStream>>,
    reader: BufReader<UnixStream>,
    next_id: Arc<AtomicI64>,
    socket: String,
}

impl Split {
    fn open(socket: &Path) -> Result<Self, Failure> {
        let shown = socket.display().to_string();
        let stream = UnixStream::connect(socket)
            .map_err(|e| fail::from_client(ClientError::Io(e), &shown, None))?;
        let reader = BufReader::new(
            stream
                .try_clone()
                .map_err(|e| fail::from_client(ClientError::Io(e), &shown, None))?,
        );
        let mut s = Self {
            writer: Arc::new(Mutex::new(stream)),
            reader,
            next_id: Arc::new(AtomicI64::new(1)),
            socket: shown,
        };
        s.call(
            methods::Hello::NAME,
            serde_json::to_value(HelloParams::new(conn::client_name())).unwrap_or_default(),
            &mut VecDeque::new(),
            None,
        )?;
        Ok(s)
    }

    fn send(
        writer: &Mutex<UnixStream>,
        next_id: &AtomicI64,
        method: &str,
        params: Value,
    ) -> std::io::Result<i64> {
        let id = next_id.fetch_add(1, Ordering::SeqCst);
        let mut line =
            serde_json::to_vec(&Request::new(Id::Num(id), method, params)).unwrap_or_default();
        line.push(b'\n');
        writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_all(&line)?;
        Ok(id)
    }

    fn read(&mut self) -> Result<Incoming, Failure> {
        let mut line = String::new();
        let n = self
            .reader
            .read_line(&mut line)
            .map_err(|e| fail::from_client(ClientError::Io(e), &self.socket, None))?;
        if n == 0 {
            return Err(fail::from_client(ClientError::Closed, &self.socket, None));
        }
        Incoming::parse(&line).map_err(|e| {
            fail::from_client(ClientError::Protocol(e.to_string()), &self.socket, None)
        })
    }

    /// A blocking call; notifications seen meanwhile go to `queued`.
    fn call(
        &mut self,
        method: &str,
        params: Value,
        queued: &mut VecDeque<Notification>,
        agent: Option<&str>,
    ) -> Result<Value, Failure> {
        let id = Self::send(&self.writer, &self.next_id, method, params)
            .map_err(|e| fail::from_client(ClientError::Io(e), &self.socket, agent))?;
        loop {
            match self.read()? {
                Incoming::Notification(n) => queued.push_back(n),
                Incoming::Response(r) if r.id == Some(Id::Num(id)) || r.id.is_none() => {
                    return r
                        .into_result()
                        .map_err(|e| fail::from_client(ClientError::Rpc(e), &self.socket, agent));
                }
                Incoming::Response(_) => {}
            }
        }
    }
}

static RESIZED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_winch(_: libc::c_int) {
    RESIZED.store(true, Ordering::SeqCst);
}

/// Puts the terminal back however we leave.
struct RawGuard(bool);

impl RawGuard {
    fn restore(&mut self) {
        if self.0 {
            let _ = crossterm::terminal::disable_raw_mode();
            self.0 = false;
        }
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

pub struct ExecOpts {
    pub interactive: bool,
    pub tty: bool,
    pub command: Vec<String>,
    pub env: Vec<String>,
}

/// `cortadis exec`: run a command (or a shell) in the agent's sandbox and exit with its code.
pub fn exec(socket: &Path, name: &str, o: ExecOpts) -> Result<(), Failure> {
    let tty = o.tty && std::io::stdin().is_terminal();
    if o.tty && !tty {
        crate::err!(
            "{}",
            crate::ui::warn("stdin is not a terminal; running without -t")
        );
    }
    let mut env = BTreeMap::new();
    for kv in &o.env {
        let (k, v) = cortadis_daemon_protocol::agent::parse_env_pair(kv).map_err(Failure::usage)?;
        env.insert(k, v);
    }
    let (cols, rows) = if tty {
        crossterm::terminal::size().unwrap_or((80, 24))
    } else {
        (0, 0)
    };
    if tty && !env.contains_key("TERM") {
        env.insert(
            "TERM".into(),
            std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".into()),
        );
    }
    let mut s = Split::open(socket)?;
    let mut queued = VecDeque::new();
    let params = ExecParams {
        name: name.into(),
        command: o.command,
        tty,
        rows,
        cols,
        env,
    };
    let started: ExecStarted = serde_json::from_value(s.call(
        methods::AgentExec::NAME,
        serde_json::to_value(&params).unwrap_or_default(),
        &mut queued,
        Some(name),
    )?)
    .map_err(|e| Failure::new("PROTOCOL", fail::exit::ERROR, e.to_string()))?;
    let exec_id = started.exec_id;

    let mut guard = RawGuard(false);
    if tty {
        crossterm::terminal::enable_raw_mode()
            .map_err(|e| Failure::new("TERMINAL", fail::exit::ERROR, e.to_string()))?;
        guard.0 = true;
        // SAFETY: the handler only stores to an atomic.
        unsafe {
            libc::signal(libc::SIGWINCH, on_winch as *const () as libc::sighandler_t);
        }
        let (w, n) = (s.writer.clone(), s.next_id.clone());
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(100));
                if RESIZED.swap(false, Ordering::SeqCst)
                    && let Ok((cols, rows)) = crossterm::terminal::size()
                {
                    let p = ExecResizeParams {
                        exec_id,
                        rows,
                        cols,
                    };
                    if Split::send(
                        &w,
                        &n,
                        methods::ExecResize::NAME,
                        serde_json::to_value(p).unwrap_or_default(),
                    )
                    .is_err()
                    {
                        return;
                    }
                }
            }
        });
    }

    // stdin -> exec.input
    let (w, n) = (s.writer.clone(), s.next_id.clone());
    if o.interactive || tty {
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin().lock();
            let mut buf = [0u8; 8192];
            loop {
                let (data, eof) = match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => (String::new(), true),
                    Ok(k) => (base64::encode(&buf[..k]), false),
                };
                let p = ExecInputParams {
                    exec_id,
                    data,
                    eof: eof && !tty,
                };
                if Split::send(
                    &w,
                    &n,
                    methods::ExecInput::NAME,
                    serde_json::to_value(p).unwrap_or_default(),
                )
                .is_err()
                    || eof
                {
                    return;
                }
            }
        });
    } else {
        let p = ExecInputParams {
            exec_id,
            data: String::new(),
            eof: true,
        };
        let _ = Split::send(
            &w,
            &n,
            methods::ExecInput::NAME,
            serde_json::to_value(p).unwrap_or_default(),
        );
    }

    // exec.output / exec.exit -> stdout, stderr, exit code
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    let code = loop {
        let n = match queued.pop_front() {
            Some(n) => n,
            None => match s.read() {
                Ok(Incoming::Notification(n)) => n,
                Ok(Incoming::Response(_)) => continue,
                Err(e) => {
                    guard.restore();
                    return Err(e);
                }
            },
        };
        match n.method.as_str() {
            EXEC_OUTPUT => {
                let Ok(o) = serde_json::from_value::<ExecOutput>(n.params) else {
                    continue;
                };
                if o.exec_id != exec_id {
                    continue;
                }
                let bytes = base64::decode(&o.data).unwrap_or_default();
                let _ = match o.stream {
                    ExecStream::Stderr => err.write_all(&bytes).and_then(|_| err.flush()),
                    _ => out.write_all(&bytes).and_then(|_| out.flush()),
                };
            }
            EXEC_EXIT => {
                let Ok(x) = serde_json::from_value::<ExecExit>(n.params) else {
                    continue;
                };
                if x.exec_id == exec_id {
                    break x.code.unwrap_or_else(|| 128 + x.signal.unwrap_or(0));
                }
            }
            _ => {}
        }
    };
    guard.restore();
    if code == 0 {
        Ok(())
    } else {
        Err(Failure::exit_quietly(code))
    }
}

/// How a session line looks, by stream: agent text plain, thoughts dim and italic, tool
/// calls and plans indented, the daemon's own lines and usage dim.
fn styled(stream: &str, text: &str) -> String {
    use crate::ui;
    match stream {
        "thought" => ui::paint(anstyle::Style::new().dimmed().italic(), text),
        "tool" => format!("  {}", ui::paint(ui::CMD, text)),
        "plan" => {
            let style = if text.starts_with("[x]") {
                ui::MUTED
            } else if text.starts_with("[~]") {
                ui::STRONG
            } else {
                anstyle::Style::new()
            };
            format!("  {}", ui::paint(style, text))
        }
        "daemon" | "usage" => ui::muted(text),
        // Replayed log lines carry no stream; the daemon's own start with these.
        "log"
            if text.starts_with("-- ")
                || text.starts_with("? decision ")
                || text.starts_with("decision ") =>
        {
            ui::muted(text)
        }
        _ => text.to_string(),
    }
}

fn print_line(ctx: &Ctx, name: &str, stream: &str, session: Option<u64>, line: &str) {
    if ctx.json {
        crate::out!(
            "{}",
            json!({ "name": name, "stream": stream, "session": session, "line": line })
        );
    } else if stream == "stderr" {
        crate::err!("{line}");
    } else {
        crate::out!("{}", styled(stream, line));
    }
}

/// Live output: streamed pieces of agent and thought text print as they come, and the
/// complete line that follows finishes them instead of printing again.
#[derive(Default)]
struct Live {
    /// The stream with a line in progress, and what of it is on screen.
    open: Option<(String, String)>,
}

impl Live {
    fn partial(&mut self, ctx: &Ctx, stream: &str, text: &str) {
        if ctx.json || text.is_empty() {
            return;
        }
        if self.open.as_ref().is_some_and(|(s, _)| s != stream) {
            self.end();
        }
        let (_, shown) = self
            .open
            .get_or_insert_with(|| (stream.to_string(), String::new()));
        shown.push_str(text);
        anstream::print!("{}", styled(stream, text).trim_start_matches("  "));
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }

    /// End a line in progress (another stream started).
    fn end(&mut self) {
        if self.open.take().is_some() {
            crate::out!();
        }
    }

    fn line(&mut self, ctx: &Ctx, name: &str, stream: &str, session: Option<u64>, line: &str) {
        if let Some((s, shown)) = self.open.take() {
            if !ctx.json
                && s == stream
                && let Some(rest) = line.strip_prefix(shown.as_str())
            {
                crate::out!("{}", styled(stream, rest));
                return;
            }
            crate::out!();
        }
        print_line(ctx, name, stream, session, line);
    }
}

/// Follow `name`'s transcript lines on `c` after `agent.logs` with `follow: true`, until the
/// daemon closes the connection or shuts down.
fn follow(ctx: &Ctx, c: &mut Conn, name: &str) -> Result<(), Failure> {
    let mut live = Live::default();
    loop {
        let n = match c.client.next_notification() {
            Ok(n) => n,
            Err(ClientError::Closed) => {
                live.end();
                return Ok(());
            }
            Err(e) => return Err(fail::from_client(e, &c.socket, Some(name))),
        };
        if n.method != EVENT_NOTIFICATION {
            continue;
        }
        let Ok(ev) = serde_json::from_value::<EventNotification>(n.params) else {
            continue;
        };
        match ev.event {
            Event::SessionOutput {
                name: who,
                session,
                stream,
                line,
                partial,
            } if who == name => {
                let stream = serde_json::to_value(stream)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                if partial {
                    live.partial(ctx, &stream, &line);
                } else {
                    live.line(ctx, name, &stream, session, &line);
                }
            }
            Event::SessionExited { name: who, exit } if who == name && !ctx.json => {
                live.end();
                crate::err!(
                    "{}",
                    crate::ui::info(
                        format!("session {} ended ({:?})", exit.session, exit.reason)
                            .to_lowercase()
                    )
                );
            }
            Event::DaemonShuttingDown => {
                live.end();
                crate::err!("{}", crate::ui::warn("the daemon is shutting down"));
                return Ok(());
            }
            _ => {}
        }
    }
}

/// `cortadis logs NAME [-f] [-n N]`. Lines come from the daemon's transcript store.
pub fn logs(
    ctx: &Ctx,
    socket: &Path,
    name: &str,
    follow_: bool,
    tail: Option<u32>,
) -> Result<(), Failure> {
    let mut c = Conn::open(socket)?;
    let r = c.call::<methods::AgentLogs>(
        &LogsParams {
            name: name.into(),
            follow: follow_,
            tail,
        },
        Some(name),
    )?;
    if !follow_ {
        if ctx.json {
            crate::out!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        } else {
            for l in &r.lines {
                crate::out!("{}", styled("log", l));
            }
        }
        return Ok(());
    }
    for l in &r.lines {
        print_line(ctx, name, "log", None, l);
    }
    follow(ctx, &mut c, name)
}

/// `cortadis attach NAME [--read-only]`: the live session log; each stdin line is sent
/// as a prompt unless read-only. Ctrl-D (or Ctrl-C) detaches; the agent keeps running.
pub fn attach(ctx: &Ctx, socket: &Path, name: &str, read_only: bool) -> Result<(), Failure> {
    let mut c = Conn::open(socket)?;
    let r = c.call::<methods::AgentLogs>(
        &LogsParams {
            name: name.into(),
            follow: true,
            tail: Some(20),
        },
        Some(name),
    )?;
    if !ctx.json {
        let how = if read_only {
            "Read-only."
        } else {
            "Type a line and press Enter to prompt it."
        };
        crate::err!(
            "{}",
            crate::ui::info(format!(
                "Attached to {name}. {how} Ctrl-D detaches; the agent keeps running."
            ))
        );
    }
    for l in &r.lines {
        print_line(ctx, name, "log", None, l);
    }
    if !read_only {
        let mut prompts = Conn::open(socket)?;
        let name = name.to_string();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(text) = line else { break };
                if text.trim().is_empty() {
                    continue;
                }
                if let Err(f) = prompts.call::<methods::AgentPrompt>(
                    &PromptParams {
                        name: name.clone(),
                        text,
                        queue: true,
                        origin: None,
                        requested_by: None,
                    },
                    Some(&name),
                ) {
                    crate::err!("{}", crate::ui::error(&f.message));
                }
            }
            std::process::exit(0);
        });
    }
    follow(ctx, &mut c, name)
}
