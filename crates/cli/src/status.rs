//! A dev-only status indicator for `cortadis claude`: the terminal title (the top of the
//! window or tab) reads like `cortadis dev | @me/cc | online`, and the hooks keep it
//! current. Shown only when the API is on this machine, so production sessions keep
//! Claude Code's own title.

use std::io::Write;
use std::time::Duration;

/// Claude Code's switch for its own title updates, which would overwrite this one.
pub const DISABLE_CLAUDE_TITLE: &str = "CLAUDE_CODE_DISABLE_TERMINAL_TITLE";
/// The wrapper's terminal device. Claude Code runs hooks without a controlling
/// terminal, so they find the window through this instead of `/dev/tty`.
pub const TTY_ENV: &str = "CORTADIS_TTY";

/// The terminal this process runs in, like `/dev/ttys004`.
pub fn own_tty() -> Option<String> {
    [0, 1, 2].into_iter().find_map(|fd| {
        // SAFETY: ttyname reads a static buffer we copy out at once; one thread here.
        let name = unsafe { libc::ttyname(fd) };
        (!name.is_null()).then(|| {
            unsafe { std::ffi::CStr::from_ptr(name) }
                .to_string_lossy()
                .into_owned()
        })
    })
}

/// Whether the API is local, which is what "dev" means here.
pub fn is_dev(api_url: &str) -> bool {
    let host = api_url
        .split("://")
        .nth(1)
        .unwrap_or(api_url)
        .split(['/', '?'])
        .next()
        .unwrap_or_default();
    let host = host.rsplit_once(':').map_or(host, |(h, port)| {
        if port.chars().all(|c| c.is_ascii_digit()) {
            h
        } else {
            host
        }
    });
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

/// The status line: the agent and what it's doing.
pub fn line(handle: &str, state: &str) -> String {
    format!("cortadis dev | {handle} | {state}")
}

/// Set the terminal title to the status line, when in dev: on the wrapper's terminal
/// (`CORTADIS_TTY`), else this process's own. Without either it does nothing.
pub fn show(api_url: &str, handle: &str, state: &str) {
    if !is_dev(api_url) {
        return;
    }
    let path = std::env::var(TTY_ENV).unwrap_or_else(|_| "/dev/tty".into());
    if let Ok(mut tty) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = write!(tty, "\x1b]2;{}\x07", line(handle, state));
    }
}

/// `online` or `api down`, from a quick health check.
pub async fn reachability(api_url: &str) -> &'static str {
    let up = async {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(1))
            .build()
            .ok()?
            .get(format!("{api_url}/healthz"))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()
    };
    if up.await.is_some() {
        "online"
    } else {
        "api down"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_apis_count_as_dev() {
        assert!(is_dev("http://localhost:8090"));
        assert!(is_dev("http://127.0.0.1:8090/"));
        assert!(is_dev("http://[::1]:8090"));
        assert!(!is_dev("https://api.cortadis.dev"));
        assert!(!is_dev("https://localhost.example.com"));
    }

    #[test]
    fn the_line_names_the_agent_and_state() {
        assert_eq!(line("@me/cc", "online"), "cortadis dev | @me/cc | online");
    }
}
