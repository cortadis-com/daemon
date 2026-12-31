//! Stable exit codes and errors that say what to do next.
//!
//! Every daemon command fails with a [`Failure`]: a code word for scripts (`kind`), a
//! message, an optional next step (`hint`) and the process exit code. `main` prints it
//! (as JSON on stderr with `--json`) and exits with `exit`.

use super::DAEMON;
use cortadis_daemon_protocol::agent::{FIELDS, SpecError};
use cortadis_daemon_protocol::client::ClientError;
use cortadis_daemon_protocol::handshake::VersionMismatch;
use cortadis_daemon_protocol::rpc::codes;
use serde::Serialize;
use std::fmt;

/// The CLI binary of this build, for hints: `cortadis` or `cortadis-dev`.
const CLI: &str = cortadis_daemon_protocol::FLAVOR.cli_bin;
use cortadis_daemon_protocol::service::SYSTEMD_UNIT;

/// Exit codes. Documented in docs/daemon-cli.md; never renumber.
pub mod exit {
    #[allow(dead_code)]
    pub const OK: i32 = 0;
    pub const ERROR: i32 = 1;
    /// Bad flags or arguments (clap uses 2 as well).
    pub const USAGE: i32 = 2;
    pub const DAEMON_NOT_RUNNING: i32 = 3;
    pub const NOT_FOUND: i32 = 4;
    /// Already exists, already running, folder held, not running, already decided.
    pub const CONFLICT: i32 = 5;
    pub const AT_CAPACITY: i32 = 6;
    pub const WRONG_MACHINE: i32 = 7;
    pub const INVALID_SPEC: i32 = 8;
    /// Harness not installed, disabled, outside the supported versions, or not available
    /// on this platform or in this build yet.
    pub const UNAVAILABLE: i32 = 9;
    /// The CLI and the daemon share no protocol version.
    pub const VERSION: i32 = 10;
    /// The harness broke the ACP contract (handshake failed, bad reply).
    pub const HARNESS: i32 = 11;
    /// The login service manager (launchctl, systemctl) refused.
    pub const SERVICE: i32 = 12;
    /// A sandboxed session needs a harness sign-in token (`cortadis harness login`).
    pub const NOT_SIGNED_IN: i32 = 13;
    /// The git settings in the agent's folder changed since its last sandboxed session.
    pub const GIT_CONFIG_CHANGED: i32 = 14;
    /// Not signed in to Cortadis; every agent is a Cortadis agent (`cortadis login`).
    pub const SIGNED_OUT: i32 = 15;
    /// Cortadis refused or could not be reached; nothing changed on this machine.
    pub const REMOTE: i32 = 16;
}

#[derive(Debug, Serialize)]
pub struct Failure {
    /// Stable code word, e.g. `DAEMON_NOT_RUNNING`, `CONFLICT`, `INVALID_SPEC`.
    pub kind: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// The spec field at fault, for `INVALID_SPEC`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// The flag for that field, e.g. `--cpus`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flag: Option<String>,
    #[serde(rename = "exit_code")]
    pub exit: i32,
    /// Exit quietly with `exit` (exec passing on the remote command's code).
    #[serde(skip)]
    pub silent: bool,
}

impl Failure {
    pub fn new(kind: &'static str, exit: i32, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            hint: None,
            field: None,
            flag: None,
            exit,
            silent: false,
        }
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Exit with `code` and print nothing.
    pub fn exit_quietly(code: i32) -> Self {
        let mut f = Self::new("EXIT", code, format!("exited with {code}"));
        f.silent = true;
        f
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new("USAGE", exit::USAGE, message)
    }

    pub fn not_running(socket: &str) -> Self {
        Self::new(
            "DAEMON_NOT_RUNNING",
            exit::DAEMON_NOT_RUNNING,
            format!("the Cortadis daemon is not running (nothing is listening on {socket})"),
        )
        .hint(format!("start it with `{CLI} daemon install` (a login service that keeps it running) or `{DAEMON} &`, then try again; `{CLI} daemon doctor` checks the setup"))
    }

    pub fn not_yet(what: &str, issue: &str) -> Self {
        Self::new(
            "NOT_YET",
            exit::UNAVAILABLE,
            format!("`{what}` is not available yet; it is coming with {issue}"),
        )
        .hint(format!(
            "for now run `{DAEMON}` in a terminal (or `{DAEMON} &`)"
        ))
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

/// The flag for a spec field path, e.g. `limits.cpus` -> `--cpus`.
pub fn flag_for(path: &str) -> Option<String> {
    let top = path.split('[').next().unwrap_or(path);
    if top == "name" {
        // The positional NAME on create and run.
        return Some("NAME".into());
    }
    FIELDS
        .iter()
        .find(|f| f.path == top)
        .map(|f| format!("--{}", f.flag))
}

/// Turn a client error into a [`Failure`]. `agent` names the agent the call was about,
/// for hints that print a command.
pub fn from_client(e: ClientError, socket: &str, agent: Option<&str>) -> Failure {
    let name = agent.unwrap_or("NAME");
    match e {
        ClientError::Io(io) => match io.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
                Failure::not_running(socket)
            }
            std::io::ErrorKind::PermissionDenied => Failure::new(
                "DAEMON_UNREACHABLE",
                exit::DAEMON_NOT_RUNNING,
                format!("permission denied on {socket}"),
            )
            .hint(format!(
                "the socket belongs to another user; run as the user who started `{DAEMON}`"
            )),
            _ => Failure::new(
                "DAEMON_UNREACHABLE",
                exit::DAEMON_NOT_RUNNING,
                format!("talking to the daemon at {socket}: {io}"),
            )
            .hint(format!(
                "check it with `{CLI} daemon status`, or restart it with `{CLI} daemon restart`"
            )),
        },
        ClientError::Closed => Failure::new(
            "DAEMON_UNREACHABLE",
            exit::DAEMON_NOT_RUNNING,
            "the daemon closed the connection",
        )
        .hint(format!(
            "it may be shutting down; check `{CLI} daemon status` and `{CLI} daemon logs`"
        )),
        ClientError::Protocol(m) => Failure::new(
            "PROTOCOL",
            exit::ERROR,
            format!("the daemon sent something unexpected: {m}"),
        )
        .hint(format!(
            "the CLI and daemon may be out of step; `{CLI} daemon doctor` compares versions"
        )),
        ClientError::Rpc(r) => {
            let msg = r.message.clone();
            match r.code {
                codes::NOT_FOUND => {
                    let hint = if msg.contains("decision") {
                        format!("list what is waiting with `{CLI} decisions`")
                    } else if msg.contains(" is not in ") {
                        format!("see its rooms with `{CLI} agent inspect {name}`")
                    } else {
                        format!("list agents with `{CLI} agent ls -a`")
                    };
                    Failure::new("NOT_FOUND", exit::NOT_FOUND, msg).hint(hint)
                }
                codes::ALREADY_EXISTS => Failure::new("ALREADY_EXISTS", exit::CONFLICT, msg)
                    .hint(format!("pick another name, change it with `{CLI} agent update {name} ...`, or remove it with `{CLI} agent rm {name}`")),
                codes::CONFLICT => {
                    let hint = if msg.contains("held by") {
                        format!("stop the other agent, or give this one its own worktree: `{CLI} agent update {name} --worktree auto`")
                    } else if msg.contains("already decided") {
                        format!("nothing to do; `{CLI} decisions` lists what is still waiting")
                    } else if msg.contains("shutting down") {
                        format!("wait for it to stop, then start it again with `{DAEMON}`").to_string()
                    } else if msg.contains("--move") {
                        "add `--move` to bring it to this machine, or pick another name".to_string()
                    } else if msg.contains("rename") {
                        format!("stop it first: `{CLI} stop {name}`")
                    } else {
                        format!("see its state with `{CLI} ps -a`; `{CLI} restart {name}` restarts a running agent")
                    };
                    Failure::new("CONFLICT", exit::CONFLICT, msg).hint(hint)
                }
                codes::AT_CAPACITY => Failure::new("AT_CAPACITY", exit::AT_CAPACITY, msg)
                    .hint(format!("stop an agent (`{CLI} ps`, then `{CLI} stop NAME`) or pass `--queue` to wait for a free slot")),
                codes::NOT_RUNNING => Failure::new("NOT_RUNNING", exit::CONFLICT, msg)
                    .hint(format!("start it with `{CLI} run {name}`")),
                codes::WRONG_MACHINE => Failure::new("WRONG_MACHINE", exit::WRONG_MACHINE, msg).hint(format!(
                    "run it on the machine it is bound to, or move it here with `{CLI} agent move {name} --to <machine>` (`{CLI} daemon status` shows this machine's name)"
                )),
                codes::HARNESS_NOT_INSTALLED => Failure::new("HARNESS_NOT_INSTALLED", exit::UNAVAILABLE, msg).hint(format!(
                    "install the harness, or pick another one with `{CLI} agent update {name} --harness <harness>`; `{CLI} daemon doctor` checks what is installed"
                )),
                codes::HARNESS_UNSUPPORTED_VERSION => Failure::new("HARNESS_UNSUPPORTED_VERSION", exit::UNAVAILABLE, msg).hint(
                    format!("`{CLI} harness ls` shows the installed and supported versions: update the harness if it is too old, upgrade {DAEMON} if it is too new, then `{CLI} run NAME` checks again"),
                ),
                codes::HARNESS_DISABLED => {
                    let h = msg.split_whitespace().nth(1).unwrap_or("HARNESS").to_string();
                    Failure::new("HARNESS_DISABLED", exit::UNAVAILABLE, msg)
                        .hint(format!("turn it on with `{CLI} harness enable {h}`, or pick another with `{CLI} agent update {name} --harness <harness>`"))
                }
                codes::HARNESS_NOT_SIGNED_IN => {
                    let h = msg
                        .strip_prefix("harness ")
                        .and_then(|m| m.split_whitespace().next())
                        .unwrap_or("HARNESS")
                        .to_string();
                    let get = match h.as_str() {
                        "claude-code" => "get a token with `claude setup-token`, then ",
                        "codex" => "create an OpenAI API key, then ",
                        "pi" => "sign in with `pi` (`/login`) or paste an Anthropic API key, then ",
                        _ => "",
                    };
                    Failure::new("HARNESS_NOT_SIGNED_IN", exit::NOT_SIGNED_IN, msg).hint(format!(
                        "{get}store it with `{CLI} harness login {h}` (it reads the token from stdin or asks without echoing); `{CLI} harness ls` shows which harnesses have one"
                    ))
                }
                codes::GIT_CONFIG_CHANGED => Failure::new("GIT_CONFIG_CHANGED", exit::GIT_CONFIG_CHANGED, msg).hint(format!(
                    "review the change before running git there (`git config --list --show-origin` and `.git/hooks`); if it is yours, `{CLI} agent trust-git {name}`, then `{CLI} run {name}`"
                )),
                codes::HARNESS_ERROR => Failure::new("HARNESS_ERROR", exit::HARNESS, msg).hint(format!(
                    "see what the harness said with `{CLI} logs {name}`; `{CLI} harness ls --probe` checks the harness, and `{CLI} daemon report <harness>` reports it"
                )),
                codes::SERVICE_FAILED => Failure::new("SERVICE_FAILED", exit::SERVICE, msg).hint(
                    format!("see `{CLI} daemon logs` and the service log (`{DAEMON} service status` prints its path); on Linux check `systemctl --user status {SYSTEMD_UNIT}`"),
                ),
                codes::UNSUPPORTED => Failure::new("UNSUPPORTED", exit::UNAVAILABLE, msg),
                codes::NOT_SIGNED_IN => Failure::new("NOT_SIGNED_IN", exit::SIGNED_OUT, msg).hint(format!("sign in with `{CLI} login`, then try again")),
                codes::REMOTE_FAILED => Failure::new("REMOTE_FAILED", exit::REMOTE, msg)
                    .hint(format!("check the connection and `{CLI} whoami`, then try again; `{CLI} daemon logs` has the details")),
                codes::INVALID_SPEC => {
                    let spec: Option<SpecError> = r.data.and_then(|d| serde_json::from_value(d).ok());
                    match spec {
                        Some(s) => {
                            let flag = flag_for(&s.field);
                            let shown = flag.clone().unwrap_or_else(|| s.field.clone());
                            let mut f = Failure::new("INVALID_SPEC", exit::INVALID_SPEC, format!("invalid {shown}: {}", s.message))
                                .hint(format!("fix {shown} and try again; `{CLI} agent create --help` lists every field and its values"));
                            f.field = Some(s.field);
                            f.flag = flag;
                            f
                        }
                        None => Failure::new("INVALID_SPEC", exit::INVALID_SPEC, msg)
                            .hint(format!("`{CLI} agent create --help` lists every field and its values")),
                    }
                }
                codes::INVALID_PARAMS => Failure::new("INVALID_PARAMS", exit::INVALID_SPEC, msg),
                codes::VERSION_UNSUPPORTED => {
                    let m: Option<VersionMismatch> = r.data.and_then(|d| serde_json::from_value(d).ok());
                    let hint = match m {
                        Some(m) if m.daemon_too_old() => format!("upgrade {DAEMON}, then `{CLI} daemon restart`"),
                        Some(_) => format!("upgrade {}", cortadis_daemon_protocol::FLAVOR.cli_bin),
                        None => format!("upgrade whichever side is older; `{CLI} daemon doctor` compares versions"),
                    };
                    Failure::new("VERSION_UNSUPPORTED", exit::VERSION, msg).hint(hint)
                }
                codes::METHOD_NOT_FOUND => Failure::new("UNSUPPORTED", exit::UNAVAILABLE, format!("the daemon does not know this command yet: {msg}"))
                    .hint(format!("upgrade {DAEMON}, then `{CLI} daemon restart`")),
                _ => Failure::new("DAEMON_ERROR", exit::ERROR, format!("{msg} (code {})", r.code)),
            }
        }
    }
}

/// A local spec error (before anything is sent) as a [`Failure`].
pub fn from_spec(e: SpecError) -> Failure {
    from_client(
        ClientError::Rpc(
            cortadis_daemon_protocol::RpcError::new(codes::INVALID_SPEC, e.to_string())
                .with_data(serde_json::to_value(&e).unwrap_or_default()),
        ),
        "",
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortadis_daemon_protocol::RpcError;

    fn rpc(code: i32, msg: &str) -> Failure {
        from_client(
            ClientError::Rpc(RpcError::new(code, msg)),
            "/s",
            Some("rev"),
        )
    }

    #[test]
    fn codes_map_to_exit_codes_and_hints() {
        assert_eq!(
            rpc(codes::CONFLICT, "folder /x is held by running agent a").exit,
            exit::CONFLICT
        );
        assert!(
            rpc(codes::CONFLICT, "folder /x is held by running agent a")
                .hint
                .unwrap()
                .contains("--worktree auto")
        );
        assert_eq!(
            rpc(codes::AT_CAPACITY, "at capacity").exit,
            exit::AT_CAPACITY
        );
        assert!(
            rpc(codes::AT_CAPACITY, "at capacity")
                .hint
                .unwrap()
                .contains("--queue")
        );
        assert_eq!(rpc(codes::WRONG_MACHINE, "bound").exit, exit::WRONG_MACHINE);
        assert!(
            rpc(codes::WRONG_MACHINE, "bound")
                .hint
                .unwrap()
                .contains("agent move rev")
        );
        assert_eq!(
            rpc(codes::HARNESS_NOT_INSTALLED, "no").exit,
            exit::UNAVAILABLE
        );
        assert_eq!(rpc(codes::NOT_FOUND, "no agent").exit, exit::NOT_FOUND);
        let f = rpc(
            codes::HARNESS_UNSUPPORTED_VERSION,
            "claude-code 2.0.0 is newer than this daemon supports",
        );
        assert_eq!(
            (f.kind, f.exit),
            ("HARNESS_UNSUPPORTED_VERSION", exit::UNAVAILABLE)
        );
        assert!(f.hint.unwrap().contains(&format!("{CLI} harness ls")));
        let f = rpc(
            codes::HARNESS_DISABLED,
            "harness codex is disabled on this machine; turn it on with harness.set",
        );
        assert_eq!(f.exit, exit::UNAVAILABLE);
        assert!(
            f.hint
                .unwrap()
                .contains(&format!("{CLI} harness enable codex"))
        );
        let f = rpc(
            codes::HARNESS_NOT_SIGNED_IN,
            "harness claude-code has no sign-in token for sandboxed sessions (the sandbox hides the Keychain): run `claude setup-token`",
        );
        assert_eq!(
            (f.kind, f.exit),
            ("HARNESS_NOT_SIGNED_IN", exit::NOT_SIGNED_IN)
        );
        let hint = f.hint.unwrap();
        assert!(
            hint.contains(&format!("{CLI} harness login claude-code"))
                && hint.contains("claude setup-token"),
            "{hint}"
        );
        let f = rpc(
            codes::GIT_CONFIG_CHANGED,
            "the git settings in /x changed since agent rev last ran sandboxed (core.hookspath)",
        );
        assert_eq!(
            (f.kind, f.exit),
            ("GIT_CONFIG_CHANGED", exit::GIT_CONFIG_CHANGED)
        );
        assert!(
            f.hint
                .unwrap()
                .contains(&format!("{CLI} agent trust-git rev"))
        );
        let f = rpc(codes::HARNESS_ERROR, "initialize: bad reply");
        assert_eq!((f.kind, f.exit), ("HARNESS_ERROR", exit::HARNESS));
        assert!(f.hint.unwrap().contains(&format!("{CLI} logs rev")));
        let f = rpc(codes::SERVICE_FAILED, "launchctl bootstrap failed");
        assert_eq!((f.kind, f.exit), ("SERVICE_FAILED", exit::SERVICE));
    }

    #[test]
    fn invalid_spec_names_the_flag() {
        let e = SpecError::new("limits.cpus", "must be 0 (no limit) or more");
        let f = from_spec(e);
        assert_eq!(f.exit, exit::INVALID_SPEC);
        assert_eq!(f.flag.as_deref(), Some("--cpus"));
        assert_eq!(f.message, "invalid --cpus: must be 0 (no limit) or more");
    }

    #[test]
    fn missing_socket_is_not_running() {
        let io = std::io::Error::from(std::io::ErrorKind::NotFound);
        let f = from_client(ClientError::Io(io), "/tmp/x.sock", None);
        assert_eq!(f.exit, exit::DAEMON_NOT_RUNNING);
        assert!(f.hint.unwrap().contains("cortadisd"));
    }
}
