//! One owner of "who am I signed in as, is the link up, why not".
//! Every surface (daemon.status, the CLI, the dashboard) reads this.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use cortadis_daemon_protocol::FLAVOR;
use cortadis_daemon_protocol::daemon::{Account, LinkState, LinkStatus, SignOutReason};
use cortadis_daemon_protocol::events::Event;

use super::connection::{Settings, host_of, is_dev};
use crate::config::Config;
use crate::daemon::Daemon;

/// The owner's sign-in from the CLI credentials file. Never stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignIn {
    pub token: String,
    pub handle: String,
}

/// Shared account and link state.
pub struct Store {
    inner: Mutex<Inner>,
}

struct Inner {
    account: Option<Account>,
    link: LinkStatus,
    /// Token that last got a 401; a reconnect waits until the file changes.
    rejected: Option<String>,
}

impl Store {
    pub fn new(config: &Config) -> Self {
        let now = unix_now();
        let Some(s) = Settings::from_config(config) else {
            let account = sign_in(&api_of(config)).map(|c| account_of(&c, &api_of(config)));
            return Self {
                inner: Mutex::new(Inner {
                    account,
                    link: LinkStatus {
                        state: LinkState::Offline,
                        since: now,
                        last_error: None,
                        reason: None,
                    },
                    rejected: None,
                }),
            };
        };
        let creds = sign_in(&s.api_url);
        let (account, link) = match &creds {
            Some(c) => (
                Some(account_of(c, &s.api_url)),
                LinkStatus {
                    state: LinkState::Reconnecting,
                    since: now,
                    last_error: None,
                    reason: None,
                },
            ),
            None => (
                None,
                LinkStatus {
                    state: LinkState::SignedOut,
                    since: now,
                    last_error: Some("not signed in".into()),
                    reason: None,
                },
            ),
        };
        Self {
            inner: Mutex::new(Inner {
                account,
                link,
                rejected: None,
            }),
        }
    }

    pub fn snapshot(&self) -> (Option<Account>, LinkStatus) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (g.account.clone(), g.link.clone())
    }

    pub fn signed_out(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .link
            .state
            == LinkState::SignedOut
    }

    pub fn signed_out_message(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .link
            .signed_out_message()
    }

    pub fn set_connected(&self, d: &Daemon, api: &str) {
        let creds = sign_in(api);
        self.update(d, |g| {
            g.account = creds.as_ref().map(|c| account_of(c, api));
            g.rejected = None;
            set_link(g, LinkState::Connected, None, None);
        });
    }

    pub fn set_reconnecting(&self, d: &Daemon, err: impl Into<String>) {
        let err = err.into();
        self.update(d, |g| {
            if g.link.state == LinkState::SignedOut {
                return;
            }
            set_link(g, LinkState::Reconnecting, Some(err), None);
        });
    }

    pub fn set_signed_out(
        &self,
        d: &Daemon,
        reason: Option<SignOutReason>,
        err: impl Into<String>,
        rejected: Option<String>,
    ) {
        let err = err.into();
        self.update(d, |g| {
            g.account = None;
            g.rejected = rejected;
            set_link(g, LinkState::SignedOut, Some(err), reason);
        });
    }

    /// Credentials file changed: refresh the account, and if we were signed
    /// out with a new token, leave signed_out so the link reconnects.
    pub fn credentials_changed(&self, d: &Daemon, api: &str) -> bool {
        let creds = sign_in(api);
        let mut wake = false;
        self.update(d, |g| match creds {
            Some(c) => {
                g.account = Some(account_of(&c, api));
                if g.link.state == LinkState::SignedOut {
                    g.rejected = None;
                    set_link(g, LinkState::Reconnecting, None, None);
                    wake = true;
                } else {
                    wake = g.link.state != LinkState::Connected;
                }
            }
            None => {
                g.account = None;
                g.rejected = None;
                set_link(g, LinkState::SignedOut, Some("not signed in".into()), None);
                wake = false;
            }
        });
        wake
    }

    fn update(&self, d: &Daemon, f: impl FnOnce(&mut Inner)) {
        let event = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let before = (g.account.clone(), g.link.clone());
            f(&mut g);
            if (g.account.clone(), g.link.clone()) != before {
                Some(Event::LinkChanged {
                    account: g.account.clone(),
                    link: g.link.clone(),
                })
            } else {
                None
            }
        };
        if let Some(e) = event {
            d.emit(e);
        }
    }
}

fn set_link(
    g: &mut Inner,
    state: LinkState,
    last_error: Option<String>,
    reason: Option<SignOutReason>,
) {
    if g.link.state != state {
        g.link.since = unix_now();
    }
    g.link.state = state;
    g.link.last_error = last_error;
    g.link.reason = reason;
}

fn account_of(c: &SignIn, api: &str) -> Account {
    Account {
        handle: c.handle.trim_start_matches('@').to_string(),
        server: server_label(api),
    }
}

/// The web host the user knows, or the API host for a local server.
pub fn server_label(api: &str) -> String {
    if api.trim_end_matches('/') == FLAVOR.api_url {
        host_of(FLAVOR.web_url).to_string()
    } else {
        host_of(api).to_string()
    }
}

fn api_of(config: &Config) -> String {
    config
        .cortadis
        .api_url
        .clone()
        .unwrap_or_else(|| FLAVOR.api_url.into())
        .trim_end_matches('/')
        .to_string()
}

/// CLI credentials folder: `CORTADIS_CONFIG_DIR`, else `dev.cortadis`.
pub fn credentials_dir() -> Option<PathBuf> {
    match std::env::var_os("CORTADIS_CONFIG_DIR").filter(|d| !d.is_empty()) {
        Some(d) => Some(PathBuf::from(d)),
        None => dirs::config_dir().map(|d| d.join(format!("dev.{}", FLAVOR.dir_name))),
    }
}

/// The credentials file for this API, matching the CLI.
pub fn credentials_file(api: &str) -> Option<PathBuf> {
    let dir = credentials_dir()?;
    if is_dev(api) {
        return Some(dir.join("credentials.toml"));
    }
    let key: String = host_of(api)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Some(dir.join("servers").join(format!("{key}.toml")))
}

/// Token and handle from the CLI credentials file.
pub fn sign_in(api: &str) -> Option<SignIn> {
    let file = credentials_file(api)?;
    let text = std::fs::read_to_string(file).ok()?;
    let table: toml::Table = toml::from_str(&text).ok()?;
    let token = table
        .get("token")
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty())?
        .to_string();
    let handle = table
        .get("handle")
        .and_then(|t| t.as_str())
        .unwrap_or_default()
        .trim_start_matches('@')
        .to_string();
    Some(SignIn { token, handle })
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// True when an error is an HTTP 401 from the socket or the API.
pub fn is_unauthorized(err: &str) -> bool {
    err.contains("HTTP 401")
        || err.contains("401 Unauthorized")
        || (err.contains("Unauthorized") && err.contains("401"))
}

pub fn sign_out_reason(err: &str) -> SignOutReason {
    if err.to_ascii_lowercase().contains("revoked") {
        SignOutReason::Revoked
    } else {
        SignOutReason::Expired
    }
}

/// Directories whose writes mean the credentials file may have changed.
pub fn watch_dirs(api: &str) -> Vec<PathBuf> {
    let Some(file) = credentials_file(api) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    if let Some(parent) = file.parent() {
        dirs.push(parent.to_path_buf());
        if parent.file_name().is_some_and(|n| n == "servers")
            && let Some(root) = parent.parent()
        {
            dirs.push(root.to_path_buf());
        }
    }
    if let Some(root) = credentials_dir()
        && !dirs.iter().any(|d| d == &root)
    {
        dirs.push(root);
    }
    dirs
}

/// Watch the credentials folders. Sends on `tx` when a write lands. Blocks
/// the calling thread; no polling.
pub fn watch_credentials(api: String, tx: tokio::sync::mpsc::UnboundedSender<()>) {
    watch_loop(&api, tx);
}

fn watch_loop(api: &str, tx: tokio::sync::mpsc::UnboundedSender<()>) {
    loop {
        let dirs: Vec<PathBuf> = watch_dirs(api).into_iter().filter(|d| d.is_dir()).collect();
        if dirs.is_empty() {
            // The CLI folder is not there yet: watch the nearest parent.
            if let Some(root) = credentials_dir() {
                let mut p = root.as_path();
                while !p.is_dir() {
                    match p.parent() {
                        Some(up) => p = up,
                        None => break,
                    }
                }
                if p.is_dir() && wait_dir(p).is_ok() {
                    if tx.send(()).is_err() {
                        return;
                    }
                    continue;
                }
            }
            std::thread::park_timeout(std::time::Duration::from_secs(3600));
            if tx.is_closed() {
                return;
            }
            continue;
        }
        let file = credentials_file(api);
        if wait_any(&dirs, file.as_deref()).is_err() {
            std::thread::park_timeout(std::time::Duration::from_secs(3600));
        }
        if tx.send(()).is_err() {
            return;
        }
    }
}

fn wait_any(dirs: &[PathBuf], file: Option<&Path>) -> std::io::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        wait_native(dirs, file)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (dirs, file);
        Err(std::io::Error::other("no directory watch on this platform"))
    }
}

fn wait_dir(dir: &Path) -> std::io::Result<()> {
    wait_any(&[dir.to_path_buf()], None)
}

/// Open a path only to receive vnode events. Directories and files both work.
#[cfg(target_os = "macos")]
fn open_watch(path: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
    }
}

#[cfg(target_os = "macos")]
fn wait_native(dirs: &[PathBuf], file: Option<&Path>) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // A directory vnode does not see an in-place rewrite of a file inside it
    // (macOS NOTE_WRITE on the dir fires for create/rename only). Watch the
    // credentials file itself so `cortadis login` is picked up.
    let mut paths: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
    if let Some(file) = file.filter(|p| p.is_file()) {
        paths.push(file);
    }
    let mut files = Vec::new();
    for path in paths {
        let f = match open_watch(path) {
            Ok(f) => f,
            Err(e) => {
                unsafe { libc::close(kq) };
                return Err(e);
            }
        };
        let kev = libc::kevent {
            ident: f.as_raw_fd() as usize,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: libc::NOTE_WRITE
                | libc::NOTE_DELETE
                | libc::NOTE_RENAME
                | libc::NOTE_ATTRIB
                | libc::NOTE_EXTEND,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let rc = unsafe { libc::kevent(kq, &kev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        if rc < 0 {
            unsafe { libc::close(kq) };
            return Err(std::io::Error::last_os_error());
        }
        files.push(f);
    }
    let mut out = libc::kevent {
        ident: 0,
        filter: 0,
        flags: 0,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    let rc = unsafe { libc::kevent(kq, std::ptr::null(), 0, &mut out, 1, std::ptr::null()) };
    unsafe { libc::close(kq) };
    if rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn wait_native(dirs: &[PathBuf], file: Option<&Path>) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mask = libc::IN_CLOSE_WRITE
        | libc::IN_MOVED_TO
        | libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_ATTRIB
        | libc::IN_MODIFY;
    let mut paths: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
    if let Some(file) = file.filter(|p| p.is_file()) {
        paths.push(file);
    }
    for path in paths {
        let c = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let wd = unsafe { libc::inotify_add_watch(fd, c.as_ptr(), mask) };
        if wd < 0 {
            unsafe { libc::close(fd) };
            return Err(std::io::Error::last_os_error());
        }
    }
    let mut buf = [0u8; 4096];
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    unsafe { libc::close(fd) };
    if n < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "windows")]
fn wait_native(dirs: &[PathBuf], _file: Option<&Path>) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FindFirstChangeNotificationW(path: *const u16, subtree: i32, filter: u32) -> isize;
        fn WaitForSingleObject(handle: isize, ms: u32) -> u32;
        fn FindCloseChangeNotification(handle: isize) -> i32;
    }
    const FILE_NOTIFY_CHANGE_LAST_WRITE: u32 = 0x10;
    const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x1;
    const INFINITE: u32 = 0xFFFF_FFFF;
    let dir = dirs
        .first()
        .ok_or_else(|| std::io::Error::other("no dir"))?;
    let mut wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let h = unsafe {
        FindFirstChangeNotificationW(
            wide.as_mut_ptr(),
            1,
            FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_FILE_NAME,
        )
    };
    if h == -1 || h == 0 {
        return Err(std::io::Error::last_os_error());
    }
    unsafe {
        WaitForSingleObject(h, INFINITE);
        FindCloseChangeNotification(h);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unauthorized_detects_401() {
        assert!(is_unauthorized("GET http://x: HTTP 401 unauthenticated"));
        assert!(is_unauthorized(
            "connecting to ws://x: HTTP error: 401 Unauthorized"
        ));
        assert!(!is_unauthorized("connection refused"));
        assert_eq!(sign_out_reason("HTTP 401 revoked"), SignOutReason::Revoked);
        assert_eq!(sign_out_reason("HTTP 401"), SignOutReason::Expired);
    }

    #[test]
    fn server_label_uses_the_web_host() {
        assert_eq!(server_label(FLAVOR.api_url), host_of(FLAVOR.web_url));
        assert_eq!(server_label("http://127.0.0.1:9"), "127.0.0.1:9");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn watch_sees_an_in_place_credentials_rewrite() {
        let dir = std::env::temp_dir().join(format!(
            "cdt-watch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("credentials.toml");
        std::fs::write(&file, "token = \"a\"\nhandle = \"ada\"\n").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let watch_dir = dir.clone();
        let watch_file = file.clone();
        std::thread::spawn(move || {
            let _ = wait_any(&[watch_dir], Some(&watch_file));
            let _ = tx.send(());
        });
        std::thread::sleep(std::time::Duration::from_millis(150));
        std::fs::write(&file, "token = \"b\"\nhandle = \"ada\"\n# refreshed\n").unwrap();
        rx.recv_timeout(std::time::Duration::from_secs(2))
            .expect("credentials rewrite was not observed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
