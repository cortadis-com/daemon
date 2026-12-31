//! Tiny MCP stdio shim for tier 2 containers. The harness talks JSON-RPC
//! lines on stdin/stdout; each line is posted to the daemon's per-session
//! channel (HTTP on a unix socket) with `CORTADIS_MCP_SECRET`.
//!
//! `--bridge PATH` is the other half of the macOS transport: it listens on
//! PATH inside the container and splices accepted connections onto this
//! process's stdio as [`frame`]s, so the daemon can hold the host end of a
//! `docker exec -i` and keep serving the session with network none.

mod frame;
#[cfg(unix)]
mod json;

use std::io::{BufRead, Read, Write};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::time::Duration;

pub use frame::{CLOSE, DATA};

const ENV_SECRET: &str = "CORTADIS_MCP_SECRET";
#[cfg(unix)]
const MAX_HEAD: usize = 16 * 1024;
#[cfg(unix)]
const MAX_BODY: usize = 4 * 1024 * 1024;

/// CLI: `--socket PATH` (harness) or `--bridge PATH` (docker exec relay).
pub fn run(args: Vec<String>) -> Result<(), String> {
    match args.as_slice() {
        [flag, path] if flag == "--socket" => {
            let secret =
                std::env::var(ENV_SECRET).map_err(|_| format!("{ENV_SECRET} is not set"))?;
            stdio(
                Path::new(path),
                secret,
                std::io::stdin().lock(),
                &mut std::io::stdout(),
            )
        }
        [flag, path] if flag == "--bridge" => bridge(Path::new(path)),
        _ => Err("usage: cortadis-mcp-shim --socket PATH | --bridge PATH".into()),
    }
}

/// MCP stdio: each JSON-RPC line goes to `sock` as HTTP; replies come back
/// one per line.
#[cfg(unix)]
pub fn stdio(
    sock: &Path,
    secret: String,
    input: impl BufRead,
    out: &mut impl Write,
) -> Result<(), String> {
    let mut client = Client {
        path: sock.to_path_buf(),
        secret,
        conn: None,
    };
    let mut session: Option<String> = None;
    for line in input.lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let id = json::parse(&line).and_then(|d| d.field("id").map(str::to_string));
        let replies = match client.post(&line, session.as_deref()) {
            Ok(r) => {
                if let Some(s) = r.session {
                    session = Some(s);
                }
                replies_of(r.status, r.sse, &r.body, id.as_deref())
            }
            Err(e) => id
                .as_ref()
                .map(|id| vec![rpc_error(id, &format!("mcp proxy: {e}"))])
                .unwrap_or_default(),
        };
        for r in replies {
            writeln!(out, "{r}").map_err(|e| e.to_string())?;
        }
        out.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn stdio(
    _sock: &Path,
    _secret: String,
    _input: impl BufRead,
    _out: &mut impl Write,
) -> Result<(), String> {
    Err("unix sockets are not supported here".into())
}

#[cfg(unix)]
fn rpc_error(id: &str, message: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32001,"message":{}}}}}"#,
        json::string(message)
    )
}

#[cfg(unix)]
fn replies_of(status: u16, sse: bool, body: &str, id: Option<&str>) -> Vec<String> {
    let msgs: Vec<String> = if sse {
        body.lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .filter(|l| json::parse(l).is_some_and(|d| d.is_rpc()))
            .map(str::to_string)
            .collect()
    } else {
        json::parse(body)
            .filter(|d| d.is_rpc())
            .map(|d| vec![d.text])
            .unwrap_or_default()
    };
    if !msgs.is_empty() {
        return msgs;
    }
    match id {
        Some(id) if status != 202 => vec![rpc_error(id, &format!("mcp proxy: HTTP {status}"))],
        _ => Vec::new(),
    }
}

#[cfg(unix)]
struct Reply {
    status: u16,
    sse: bool,
    session: Option<String>,
    body: String,
    close: bool,
}

#[cfg(unix)]
struct Client {
    path: PathBuf,
    secret: String,
    conn: Option<std::io::BufReader<std::os::unix::net::UnixStream>>,
}

#[cfg(unix)]
impl Client {
    fn post(&mut self, body: &str, session: Option<&str>) -> std::io::Result<Reply> {
        let mut head = format!(
            "POST /mcp HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {}\r\ncontent-type: application/json\r\naccept: application/json, text/event-stream\r\ncontent-length: {}\r\n",
            self.secret,
            body.len()
        );
        if let Some(s) = session {
            head.push_str(&format!("mcp-session-id: {s}\r\n"));
        }
        head.push_str("\r\n");
        let mut msg = head.into_bytes();
        msg.extend_from_slice(body.as_bytes());
        let reused = self.conn.is_some();
        match self.exchange(&msg) {
            Err(e) if reused && e.kind() == std::io::ErrorKind::ConnectionAborted => {
                self.conn = None;
                self.exchange(&msg)
            }
            r => r,
        }
    }

    fn exchange(&mut self, msg: &[u8]) -> std::io::Result<Reply> {
        let conn = match self.conn.as_mut() {
            Some(c) => c,
            None => self
                .conn
                .insert(std::io::BufReader::new(connect(&self.path)?)),
        };
        let stale =
            |e: std::io::Error| std::io::Error::new(std::io::ErrorKind::ConnectionAborted, e);
        conn.get_mut().write_all(msg).map_err(stale)?;
        conn.get_mut().flush().map_err(stale)?;
        let mut status_line = String::new();
        if conn.read_line(&mut status_line).map_err(stale)? == 0 {
            return Err(stale(std::io::Error::other("closed")));
        }
        let r = read_reply(conn, &status_line);
        match r {
            Ok(r) => {
                if r.close {
                    self.conn = None;
                }
                Ok(r)
            }
            Err(e) => {
                self.conn = None;
                Err(e)
            }
        }
    }
}

#[cfg(unix)]
fn connect(path: &Path) -> std::io::Result<std::os::unix::net::UnixStream> {
    let s = std::os::unix::net::UnixStream::connect(path)?;
    s.set_read_timeout(Some(Duration::from_secs(300)))?;
    Ok(s)
}

#[cfg(unix)]
fn read_reply(conn: &mut impl BufRead, status_line: &str) -> std::io::Result<Reply> {
    let bad = |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, m.to_string());
    let status: u16 = status_line
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| bad("bad status line"))?;
    let mut len: Option<usize> = None;
    let mut sse = false;
    let mut session = None;
    let mut close = false;
    loop {
        let mut l = String::new();
        if conn.read_line(&mut l)? == 0 {
            return Err(bad("closed in the headers"));
        }
        let l = l.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            let k = k.trim();
            let v = v.trim();
            if k.eq_ignore_ascii_case("content-length") {
                len = v.parse().ok();
            } else if k.eq_ignore_ascii_case("content-type") {
                sse = v.starts_with("text/event-stream");
            } else if k.eq_ignore_ascii_case("mcp-session-id") {
                session = Some(v.to_string());
            } else if k.eq_ignore_ascii_case("connection") {
                close = v.eq_ignore_ascii_case("close");
            }
        }
        if l.len() > MAX_HEAD {
            return Err(bad("headers too large"));
        }
    }
    let len = len.ok_or_else(|| bad("no content-length"))?;
    if len > MAX_BODY {
        return Err(bad("reply too large"));
    }
    let mut body = vec![0; len];
    conn.read_exact(&mut body)?;
    Ok(Reply {
        status,
        sse,
        session,
        body: String::from_utf8_lossy(&body).into_owned(),
        close,
    })
}

/// Listen on `path` and splice each client onto stdin/stdout as frames.
/// One client at a time: the harness shim keeps a single HTTP connection.
pub fn bridge(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        bridge_unix(path)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err("unix sockets are not supported here".into())
    }
}

#[cfg(unix)]
fn bridge_unix(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));

    let (from_daemon, incoming) = mpsc::channel::<Option<Vec<u8>>>();
    thread::spawn(move || {
        let mut stdin = std::io::stdin();
        loop {
            match frame::read(&mut stdin) {
                Ok(Some((frame::DATA, payload))) => {
                    if from_daemon.send(Some(payload)).is_err() {
                        return;
                    }
                }
                Ok(Some((frame::CLOSE, _))) | Ok(Some(_)) | Ok(None) | Err(_) => {
                    let _ = from_daemon.send(None);
                    return;
                }
            }
        }
    });

    let stdout = Arc::new(std::sync::Mutex::new(std::io::stdout()));
    for conn in listener.incoming() {
        let conn = conn.map_err(|e| e.to_string())?;
        let mut writer = conn.try_clone().map_err(|e| e.to_string())?;
        let done = Arc::new(AtomicBool::new(false));
        let done2 = done.clone();
        let out = stdout.clone();
        thread::spawn(move || {
            let mut conn = conn;
            let mut buf = [0u8; 8192];
            loop {
                match conn.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut w = out.lock().unwrap();
                        if frame::write(&mut *w, frame::DATA, &buf[..n]).is_err() {
                            break;
                        }
                    }
                }
            }
            let mut w = out.lock().unwrap();
            let _ = frame::write(&mut *w, frame::CLOSE, &[]);
            done2.store(true, Ordering::SeqCst);
        });
        loop {
            if done.load(Ordering::SeqCst) {
                break;
            }
            match incoming.recv_timeout(Duration::from_millis(5)) {
                Ok(Some(payload)) => {
                    if writer.write_all(&payload).is_err() {
                        break;
                    }
                    let _ = writer.flush();
                }
                Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
    Ok(())
}

/// Write a frame (the daemon uses the same codec).
pub fn write_frame(w: &mut impl Write, kind: u8, payload: &[u8]) -> std::io::Result<()> {
    frame::write(w, kind, payload)
}

/// Read a frame (the daemon uses the same codec).
pub fn read_frame(r: &mut impl Read) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    frame::read(r)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;

    fn answer(mut s: impl Read + Write, drop_after: bool) {
        let mut r = BufReader::new(&mut s);
        loop {
            let mut len = 0usize;
            loop {
                let mut l = String::new();
                if r.read_line(&mut l).unwrap_or(0) == 0 {
                    return;
                }
                if l == "\r\n" {
                    break;
                }
                if let Some(v) = l.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; len];
            r.read_exact(&mut body).unwrap();
            let id = json::parse(std::str::from_utf8(&body).unwrap())
                .and_then(|d| d.field("id").map(str::to_string))
                .unwrap_or_else(|| "null".into());
            let reply = format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{}}}}"#);
            let msg = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nmcp-session-id: s1\r\ncontent-length: {}\r\n\r\n{reply}",
                reply.len()
            );
            r.get_mut().write_all(msg.as_bytes()).unwrap();
            if drop_after {
                return;
            }
        }
    }

    fn lines(n: usize) -> String {
        (1..=n)
            .map(|i| format!("{{\"jsonrpc\":\"2.0\",\"id\":{i},\"method\":\"tools/list\"}}\n"))
            .collect()
    }

    #[test]
    fn stdio_talks_to_a_session_socket() {
        let dir = std::env::temp_dir().join(format!("cms-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sock");
        let l = UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            for s in l.incoming() {
                answer(s.unwrap(), false);
            }
        });
        let mut out = Vec::new();
        stdio(&path, "s3cret".into(), lines(3).as_bytes(), &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out.lines().count(), 3, "{out}");
        assert!(out.contains("\"id\":3"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replies_from_sse_and_errors() {
        let id = "7";
        let one = r#"{"jsonrpc":"2.0","id":7,"result":{}}"#;
        assert_eq!(replies_of(200, false, one, Some(id)).len(), 1);
        let sse = format!("event: message\ndata: {one}\n\n");
        assert_eq!(replies_of(200, true, &sse, Some(id)), vec![one.to_string()]);
        assert!(replies_of(202, false, "", None).is_empty());
        let e = &replies_of(401, false, "{}", Some(id))[0];
        assert!(e.contains("HTTP 401") && e.contains("\"id\":7"), "{e}");
    }
}
