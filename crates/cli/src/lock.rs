//! One running copy of an agent per machine. `cortadis claude` and `cortadis codex`
//! each hold an exclusive lock on the agent's lock file while they run, so two of them
//! never answer the same messages. The lock goes away with the process, even on a crash.

use crate::creds;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::Path;

/// Held for as long as the agent runs here.
pub struct AgentLock(File);

/// Take the agent's lock, saying what holds it (`"cortadis claude"`, `"cortadis codex"`),
/// or fail naming the copy that already runs.
pub fn acquire(handle: &str, what: &str) -> anyhow::Result<AgentLock> {
    acquire_in(
        &cortadis_daemon_protocol::paths::cli_locks_dir(&creds::config_dir()?),
        handle,
        what,
    )
}

fn acquire_in(dir: &Path, handle: &str, what: &str) -> anyhow::Result<AgentLock> {
    let path = dir.join(format!(
        "{}.lock",
        handle.trim_start_matches('@').replace('/', "-")
    ));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            let mut holder = String::new();
            let _ = file.read_to_string(&mut holder);
            anyhow::bail!(
                "{handle} is already running on this machine ({}). Stop that one first, \
                 so the agent doesn't answer twice.",
                holder.trim()
            );
        }
        Err(TryLockError::Error(err)) => return Err(err.into()),
    }
    file.set_len(0)?;
    write!(file, "{what}, pid {}", std::process::id())?;
    Ok(AgentLock(file))
}

impl AgentLock {
    /// Keep the lock across `exec`, so the program this process becomes holds it until
    /// it exits. The pid stays the same, so the note in the file stays right.
    pub fn keep_across_exec(&self) -> anyhow::Result<()> {
        let fd = self.0.as_raw_fd();
        // SAFETY: fcntl on a file descriptor we own; only the close-on-exec flag changes.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_copy_is_refused_until_the_first_ends() {
        let dir = std::env::temp_dir().join(format!("cortadis-lock-{}", std::process::id()));
        let first = acquire_in(&dir, "@me/cc", "cortadis claude").unwrap();
        let err = acquire_in(&dir, "@me/cc", "cortadis codex")
            .err()
            .unwrap()
            .to_string();
        assert!(
            err.contains("already running") && err.contains("cortadis claude, pid"),
            "{err}"
        );
        assert!(acquire_in(&dir, "@me/other", "cortadis claude").is_ok());
        drop(first);
        assert!(acquire_in(&dir, "@me/cc", "cortadis claude").is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }
}
