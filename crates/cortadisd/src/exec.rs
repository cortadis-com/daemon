//! `agent.exec`: a command or interactive shell in the agent's sandbox,
//! streamed over the connection that asked for it.

use std::sync::Arc;

use cortadis_daemon_protocol::exec::{ExecParams, ExecStarted};
use cortadis_daemon_protocol::rpc::RpcError;
use tokio::sync::mpsc;

use crate::daemon::Daemon;

pub enum ExecCtl {
    Input(Vec<u8>, bool),
    Resize(u16, u16),
    Kill(i32),
}

/// Dropping the handle kills the process.
pub struct ExecHandle {
    pub tx: mpsc::UnboundedSender<ExecCtl>,
}

#[cfg(unix)]
pub use unix::start;

#[cfg(not(unix))]
pub async fn start(
    _d: &Arc<Daemon>,
    _out: mpsc::Sender<String>,
    _p: ExecParams,
) -> Result<(ExecStarted, ExecHandle), RpcError> {
    use cortadis_daemon_protocol::rpc::codes;
    Err(RpcError::new(
        codes::UNSUPPORTED,
        "agent.exec is not supported on this platform yet",
    ))
}

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::process::Stdio;
    use std::time::Duration;

    use cortadis_daemon_protocol::base64;
    use cortadis_daemon_protocol::events::{Event, OutputStream};
    use cortadis_daemon_protocol::exec::{
        EXEC_EXIT, EXEC_OUTPUT, ExecExit, ExecOutput, ExecStream,
    };
    use cortadis_daemon_protocol::rpc::{Notification, codes};
    use tokio::io::unix::AsyncFd;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
    use tokio::process::Child;

    use super::*;
    use crate::agents::session_log;
    use crate::sandbox;

    pub async fn start(
        d: &Arc<Daemon>,
        out: mpsc::Sender<String>,
        p: ExecParams,
    ) -> Result<(ExecStarted, ExecHandle), RpcError> {
        let (spec, workdir) = d.agents.exec_target(d, &p.name)?;
        let vm = spec.isolation == cortadis_daemon_protocol::agent::Isolation::Vm;
        let argv = if !p.command.is_empty() {
            p.command.clone()
        } else if vm {
            // The runner image's shell, not the host's.
            vec!["/bin/bash".into()]
        } else {
            vec![std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into())]
        };
        let shown = argv.join(" ");
        let mut argv = argv;
        let resolved = if vm {
            Some(argv[0].clone())
        } else {
            sandbox::resolve(&argv[0], &spec)
        };
        match resolved {
            Some(p) => argv[0] = p,
            None => {
                return Err(RpcError::new(
                    codes::INVALID_PARAMS,
                    format!("{}: command not found", argv[0]),
                ));
            }
        }
        let exec_id = d.next_id();
        let sandbox::Sandboxed {
            mut cmd,
            guard,
            info: sandbox_info,
            ..
        } = {
            let mut env_keys: Vec<String> = p.env.keys().cloned().collect();
            if p.tty {
                env_keys.push("TERM".into());
            }
            let opts = sandbox::Opts {
                tty: p.tty,
                env_keys,
                ..Default::default()
            };
            sandbox::command(d, &spec, &workdir, &argv, &opts)?
        };
        cmd.env("CORTADIS_EXEC", exec_id.to_string())
            .envs(&p.env)
            .kill_on_drop(true);

        let spawn_err =
            |e: io::Error| RpcError::new(codes::INVALID_PARAMS, format!("{}: {e}", argv[0]));
        let (child, master) = if p.tty {
            let (master, slave) = open_pty(p.rows, p.cols)
                .map_err(|e| RpcError::new(codes::INTERNAL_ERROR, e.to_string()))?;
            if !p.env.contains_key("TERM") {
                cmd.env("TERM", "xterm-256color");
            }
            let stdin = slave.try_clone().map_err(spawn_err)?;
            let stdout = slave.try_clone().map_err(spawn_err)?;
            cmd.stdin(Stdio::from(stdin))
                .stdout(Stdio::from(stdout))
                .stderr(Stdio::from(slave));
            // SAFETY: only async-signal-safe calls between fork and exec.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let child = cmd.spawn().map_err(spawn_err)?;
            drop(cmd);
            (child, Some(master))
        } else {
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0);
            (cmd.spawn().map_err(spawn_err)?, None)
        };
        let pid = child.id().unwrap_or(0);
        let name = p.name.clone();
        if p.tty {
            d.agents.shell_delta(d, &name, 1);
            session_log(
                d,
                &name,
                None,
                OutputStream::Daemon,
                &format!("-- owner opened a shell (exec {exec_id}, pid {pid})"),
            );
            d.emit(Event::ShellOpened {
                name: name.clone(),
                exec_id,
            });
        } else {
            session_log(
                d,
                &name,
                None,
                OutputStream::Daemon,
                &format!("-- owner ran: {shown} (exec {exec_id})"),
            );
        }
        session_log(
            d,
            &name,
            None,
            OutputStream::Daemon,
            &format!(
                "   exec {exec_id} {}",
                crate::agents::sandbox_line(&sandbox_info)
            ),
        );
        let (tx, rx) = mpsc::unbounded_channel();
        let d2 = d.clone();
        tokio::spawn(async move {
            let res = match master {
                Some(m) => run_pty(child, m, rx, &out, exec_id).await,
                None => run_pipes(child, rx, &out, exec_id).await,
            };
            drop(guard);
            let (code, signal) = res;
            send(
                &out,
                EXEC_EXIT,
                &ExecExit {
                    exec_id,
                    code,
                    signal,
                },
            )
            .await;
            if p.tty {
                d2.agents.shell_delta(&d2, &name, -1);
                session_log(
                    &d2,
                    &name,
                    None,
                    OutputStream::Daemon,
                    &format!("-- shell closed (exec {exec_id})"),
                );
                d2.emit(Event::ShellClosed { name, exec_id });
            }
        });
        Ok((
            ExecStarted {
                exec_id,
                pid,
                workdir,
                sandbox: Some(sandbox_info),
            },
            ExecHandle { tx },
        ))
    }

    async fn send<T: serde::Serialize>(out: &mpsc::Sender<String>, method: &str, v: &T) {
        let n = Notification::new(method, serde_json::to_value(v).unwrap_or_default());
        let _ = out
            .send(serde_json::to_string(&n).unwrap_or_default())
            .await;
    }

    async fn output(out: &mpsc::Sender<String>, exec_id: u64, stream: ExecStream, data: &[u8]) {
        send(
            out,
            EXEC_OUTPUT,
            &ExecOutput {
                exec_id,
                stream,
                data: base64::encode(data),
            },
        )
        .await;
    }

    fn status(st: io::Result<std::process::ExitStatus>) -> (Option<i32>, Option<i32>) {
        use std::os::unix::process::ExitStatusExt;
        match st {
            Ok(s) => (s.code(), s.signal()),
            Err(_) => (None, None),
        }
    }

    fn signal(child: &Child, group: bool, sig: i32) {
        if let Some(pid) = child.id() {
            let pid = pid as i32;
            // SAFETY: kill(2) on our own child (or its group).
            unsafe { libc::kill(if group { -pid } else { pid }, sig) };
        }
    }

    async fn run_pipes(
        mut child: Child,
        mut rx: mpsc::UnboundedReceiver<ExecCtl>,
        out: &mpsc::Sender<String>,
        exec_id: u64,
    ) -> (Option<i32>, Option<i32>) {
        let mut stdin = child.stdin.take();
        let readers = [
            child
                .stdout
                .take()
                .map(|r| tokio::spawn(pump(r, out.clone(), exec_id, ExecStream::Stdout))),
            child
                .stderr
                .take()
                .map(|r| tokio::spawn(pump(r, out.clone(), exec_id, ExecStream::Stderr))),
        ];
        let st = loop {
            tokio::select! {
                st = child.wait() => break st,
                c = rx.recv() => match c {
                    Some(ExecCtl::Input(data, eof)) => {
                        if let Some(s) = stdin.as_mut() {
                            let _ = s.write_all(&data).await;
                        }
                        if eof {
                            stdin = None;
                        }
                    }
                    Some(ExecCtl::Resize(..)) => {}
                    Some(ExecCtl::Kill(sig)) => signal(&child, true, sig),
                    // The connection went away.
                    None => signal(&child, true, libc::SIGKILL),
                },
            }
        };
        for r in readers.into_iter().flatten() {
            let _ = tokio::time::timeout(Duration::from_secs(1), r).await;
        }
        status(st)
    }

    async fn pump<R: AsyncRead + Unpin>(
        mut r: R,
        out: mpsc::Sender<String>,
        exec_id: u64,
        stream: ExecStream,
    ) {
        let mut buf = vec![0u8; 8192];
        while let Ok(n) = r.read(&mut buf).await {
            if n == 0 {
                break;
            }
            output(&out, exec_id, stream, &buf[..n]).await;
        }
    }

    async fn run_pty(
        mut child: Child,
        master: OwnedFd,
        mut rx: mpsc::UnboundedReceiver<ExecCtl>,
        out: &mpsc::Sender<String>,
        exec_id: u64,
    ) -> (Option<i32>, Option<i32>) {
        // SAFETY: master is an OwnedFd that stays open for the AsyncFd's lifetime.
        let fd = match unsafe { AsyncFd::register(master) } {
            Ok(fd) => fd,
            Err(_) => {
                signal(&child, false, libc::SIGKILL);
                return status(child.wait().await);
            }
        };
        let mut buf = vec![0u8; 8192];
        let mut open = true;
        let st = loop {
            tokio::select! {
                st = child.wait() => break st,
                r = read_fd(&fd, &mut buf), if open => match r {
                    Ok(0) | Err(_) => open = false,
                    Ok(n) => output(out, exec_id, ExecStream::Pty, &buf[..n]).await,
                },
                c = rx.recv() => match c {
                    Some(ExecCtl::Input(data, _)) => { let _ = write_fd(&fd, &data).await; }
                    Some(ExecCtl::Resize(rows, cols)) => set_size(fd.get_ref().as_raw_fd(), rows, cols),
                    Some(ExecCtl::Kill(sig)) => signal(&child, true, sig),
                    None => signal(&child, true, libc::SIGKILL),
                },
            }
        };
        // Whatever the shell printed last.
        let _ = tokio::time::timeout(Duration::from_millis(500), async {
            while open {
                match read_fd(&fd, &mut buf).await {
                    Ok(0) | Err(_) => open = false,
                    Ok(n) => output(out, exec_id, ExecStream::Pty, &buf[..n]).await,
                }
            }
        })
        .await;
        status(st)
    }

    fn open_pty(rows: u16, cols: u16) -> io::Result<(OwnedFd, OwnedFd)> {
        let mut m: libc::c_int = -1;
        let mut s: libc::c_int = -1;
        let mut ws = libc::winsize {
            ws_row: if rows == 0 { 24 } else { rows },
            ws_col: if cols == 0 { 80 } else { cols },
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: valid out pointers; null name and termios are allowed.
        let rc = unsafe {
            libc::openpty(
                &mut m,
                &mut s,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut ws,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openpty returned two fresh fds we now own.
        let (master, slave) = unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) };
        for fd in [m, s] {
            // SAFETY: fcntl on fds we own.
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        // SAFETY: as above.
        unsafe {
            let fl = libc::fcntl(m, libc::F_GETFL);
            libc::fcntl(m, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
        Ok((master, slave))
    }

    fn set_size(fd: i32, rows: u16, cols: u16) {
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCSWINSZ with a valid winsize.
        unsafe { libc::ioctl(fd, libc::TIOCSWINSZ as _, &ws) };
    }

    async fn read_fd(fd: &AsyncFd<OwnedFd>, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut g = fd.readable().await?;
            // SAFETY: buf is valid for buf.len() bytes.
            match g.try_io(|i| {
                cvt(unsafe { libc::read(i.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) })
            }) {
                Ok(r) => return r,
                Err(_) => continue,
            }
        }
    }

    async fn write_fd(fd: &AsyncFd<OwnedFd>, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let mut g = fd.writable().await?;
            // SAFETY: data is valid for data.len() bytes.
            match g.try_io(|i| {
                cvt(unsafe { libc::write(i.as_raw_fd(), data.as_ptr().cast(), data.len()) })
            }) {
                Ok(Ok(n)) => data = &data[n..],
                Ok(Err(e)) => return Err(e),
                Err(_) => continue,
            }
        }
        Ok(())
    }

    fn cvt(n: isize) -> io::Result<usize> {
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }
}
