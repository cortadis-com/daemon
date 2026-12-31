//! Single instance: an exclusive lock on `<socket>.lock`, which also holds
//! the pid. Whoever holds the lock owns the socket, so a leftover socket file
//! from a crashed daemon is safe to remove.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub struct InstanceLock {
    _file: File,
}

pub enum LockError {
    /// Another daemon holds the lock.
    Running(Option<u32>),
    Io(std::io::Error),
}

pub fn lock_path(socket: &Path) -> PathBuf {
    let mut paths = cortadis_daemon_protocol::paths::Paths::at(
        socket.parent().unwrap_or_else(|| Path::new(".")),
    );
    paths.socket = socket.to_path_buf();
    paths.lock_file()
}

impl InstanceLock {
    pub fn acquire(socket: &Path) -> Result<Self, LockError> {
        let file = Self::open(socket)?;
        Self::finish(file)
    }

    /// Wait until no other daemon holds the lock (the login service uses
    /// this, so a foreground daemon hands over when it exits). Blocks in the
    /// kernel; no polling.
    pub fn acquire_wait(socket: &Path) -> Result<Self, LockError> {
        let file = Self::open(socket)?;
        file.lock().map_err(LockError::Io)?;
        Self::write_pid(file)
    }

    fn open(socket: &Path) -> Result<File, LockError> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path(socket))
            .map_err(LockError::Io)
    }

    fn finish(mut file: File) -> Result<Self, LockError> {
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let mut s = String::new();
                let _ = file.read_to_string(&mut s);
                return Err(LockError::Running(s.trim().parse().ok()));
            }
            Err(TryLockError::Error(e)) => return Err(LockError::Io(e)),
        }
        Self::write_pid(file)
    }

    fn write_pid(mut file: File) -> Result<Self, LockError> {
        file.set_len(0).map_err(LockError::Io)?;
        file.seek(SeekFrom::Start(0)).map_err(LockError::Io)?;
        write!(file, "{}", std::process::id()).map_err(LockError::Io)?;
        file.flush().map_err(LockError::Io)?;
        Ok(Self { _file: file })
    }
}
