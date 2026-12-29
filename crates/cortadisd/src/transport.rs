//! Local transports: a Unix socket, or a named pipe on Windows (not yet).

#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
pub use windows::*;

#[cfg(unix)]
mod unix {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::Arc;

    use tokio::net::UnixListener;

    use crate::daemon::Daemon;

    pub struct Listener(UnixListener);

    /// Bind the socket with mode 0600. Call only while holding the instance lock.
    pub fn bind(path: &Path) -> std::io::Result<Listener> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::remove_file(path) {
            Ok(()) => log::info!("removed stale socket {}", path.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // Create the socket with no group/other bits, then make it explicit.
        // SAFETY: umask only changes this process's file creation mask.
        let old = unsafe { libc::umask(0o177) };
        let res = UnixListener::bind(path);
        unsafe { libc::umask(old) };
        let l = res?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Listener(l))
    }

    impl Listener {
        pub async fn run(self, d: Arc<Daemon>) {
            loop {
                match self.0.accept().await {
                    Ok((stream, _)) => {
                        if !same_user(&stream) {
                            log::warn!("refused connection from another user");
                            continue;
                        }
                        #[cfg(target_os = "linux")]
                        if from_sandbox(&stream) {
                            log::warn!("refused connection from inside an agent sandbox");
                            continue;
                        }
                        let d = d.clone();
                        tokio::spawn(async move {
                            let (rd, wr) = stream.into_split();
                            crate::server::serve_conn(d, rd, wr).await;
                        });
                    }
                    Err(e) => log::error!("accept: {e}"),
                }
            }
        }
    }

    /// A client inside an agent sandbox carries the sandbox's seccomp
    /// filter, which it cannot shed (Landlock before ABI 9 does not filter
    /// connects to UNIX sockets, so this is what keeps agents off the socket).
    #[cfg(target_os = "linux")]
    fn from_sandbox(stream: &tokio::net::UnixStream) -> bool {
        use crate::sandbox::linux::seccomp_filters;
        match stream.peer_cred().ok().and_then(|c| c.pid()) {
            Some(pid) => seccomp_filters(&pid.to_string()) > seccomp_filters("self"),
            None => false,
        }
    }

    fn same_user(stream: &tokio::net::UnixStream) -> bool {
        match stream.peer_cred() {
            // SAFETY: getuid has no preconditions.
            Ok(c) => c.uid() == unsafe { libc::getuid() },
            Err(_) => false,
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::path::Path;
    use std::sync::Arc;

    use crate::daemon::Daemon;

    pub struct Listener;

    // TODO: named pipe transport with a user-only DACL.
    pub fn bind(_path: &Path) -> std::io::Result<Listener> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "the named pipe transport is not implemented yet",
        ))
    }

    impl Listener {
        pub async fn run(self, _d: Arc<Daemon>) {}
    }
}
