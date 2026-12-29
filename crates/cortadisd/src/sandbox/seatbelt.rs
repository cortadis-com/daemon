//! macOS: Seatbelt through `/usr/bin/sandbox-exec` with a profile generated
//! from the [`Policy`]. Later rules win in SBPL, so the order below is the
//! precedence: writes are denied except the policy's write list, read-only
//! mounts and git hooks are carved back out, `.env*` files outside the
//! workdir and mounts are hidden, secret locations are hidden last.

use std::fmt::Write;
use std::path::{Path, PathBuf};

use cortadis_daemon_protocol::agent::Network;

use super::policy::Policy;

pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

fn q(p: &Path) -> String {
    let s = p.display().to_string();
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Escape a literal path for an SBPL regex.
fn re(p: &Path) -> String {
    let mut out = String::new();
    for c in p.display().to_string().chars() {
        if "\\.^$|?*+()[]{}\"".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn subpaths(ps: &[std::path::PathBuf]) -> String {
    ps.iter()
        .map(|p| format!(" (subpath {})", q(p)))
        .collect::<String>()
}

pub fn profile(p: &Policy) -> String {
    let mut s = String::from("(version 1)\n(allow default)\n");
    // Writes.
    s.push_str("(deny file-write*)\n");
    let _ = write!(s, "(allow file-write*{}", subpaths(&p.write));
    for pre in &p.write_prefix {
        let _ = write!(s, " (regex #\"^{}\")", re(pre));
    }
    s.push_str(")\n");
    let carve: Vec<_> = p.read_only.iter().chain(&p.deny_write).cloned().collect();
    if !carve.is_empty() {
        let _ = writeln!(s, "(deny file-write*{})", subpaths(&carve));
    }
    for e in &p.deny_write_entry {
        let _ = writeln!(s, "(deny file-write* (literal {}))", q(e));
    }
    // `.env*` files outside the workdir and mounts.
    let _ = writeln!(
        s,
        "(deny file-read* file-write* (require-all (regex #\"/\\.env[^/]*$\") (require-not (require-any{}))))",
        subpaths(&p.env_ok)
    );
    // Secrets last. A deny path that contains the workdir (the daemon's
    // folder holds agent worktrees) still lets the workdir through.
    for d in &p.deny {
        if p.workdir.starts_with(d) {
            let _ = writeln!(
                s,
                "(deny file-read* file-write* (require-all (subpath {}) (require-not (subpath {}))))",
                q(d),
                q(&p.workdir)
            );
        } else {
            let _ = writeln!(s, "(deny file-read* file-write* (subpath {}))", q(d));
        }
    }
    // The folders between a hidden folder and the workdir (or a mount)
    // inside it: their metadata only, so tools that lstat every component
    // of a path (Claude Code vets settings paths that way) can reach the
    // workdir. Listings and contents stay hidden.
    let shown = shown_ancestors(p);
    if !shown.is_empty() {
        s.push_str("(allow file-read-metadata");
        for a in &shown {
            let _ = write!(s, " (literal {})", q(a));
        }
        s.push_str(")\n");
    }
    // Network.
    match p.network {
        Network::Full => {}
        Network::None | Network::Allowlist => {
            s.push_str("(deny network*)\n(allow network* (remote unix-socket))\n");
            s.push_str("(allow network-bind network-inbound (local ip \"localhost:*\"))\n");
            if let (Network::Allowlist, Some(port)) = (p.network, p.proxy_port) {
                let _ = writeln!(
                    s,
                    "(allow network-outbound (remote ip \"localhost:{port}\"))"
                );
                // Local servers the allowlist names (`127.0.0.1:8787`).
                // Seatbelt cannot tell the sandbox's own listeners apart,
                // so other local ports stay closed even to them.
                for lp in &p.loopback_ports {
                    let _ = writeln!(s, "(allow network-outbound (remote ip \"localhost:{lp}\"))");
                }
            }
        }
    }
    // UNIX sockets are network, not files, to Seatbelt: keep the daemon's
    // socket (and any in hidden folders) out of reach in every mode.
    for d in p.deny.iter().filter(|d| !p.workdir.starts_with(d)) {
        let _ = writeln!(
            s,
            "(deny network-outbound (remote unix-socket (subpath {})))",
            q(d)
        );
    }
    // The session's MCP socket, exactly that path, after the denies.
    for u in &p.unix_sockets {
        let _ = writeln!(
            s,
            "(allow network-outbound (remote unix-socket (path-literal {})))",
            q(u)
        );
    }
    s
}

/// Folders from a hidden folder down to (not including) the workdir, a
/// writable folder or a read-only mount below it.
fn shown_ancestors(p: &Policy) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let roots = std::iter::once(&p.workdir)
        .chain(&p.write)
        .chain(&p.read_only);
    for r in roots {
        for d in p.deny.iter().filter(|d| r.starts_with(d) && r != *d) {
            for a in r.ancestors().skip(1) {
                if !a.starts_with(d) {
                    break;
                }
                if !out.iter().any(|o| o == a) {
                    out.push(a.to_path_buf());
                }
            }
        }
    }
    out
}

/// The command line that runs `argv` under the profile.
pub fn wrap(p: &Policy, argv: &[String]) -> Vec<String> {
    let mut v = vec![SANDBOX_EXEC.to_string(), "-p".into(), profile(p)];
    v.extend(argv.iter().cloned());
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortadis_daemon_protocol::agent::Network;

    #[test]
    fn listed_loopback_ports_are_reachable_with_allowlist_only() {
        let profile_for = |network| {
            profile(&Policy {
                workdir: "/tmp/w".into(),
                network,
                proxy_port: Some(4000),
                loopback_ports: vec![4242],
                ..Policy::default()
            })
        };
        let allow = "(allow network-outbound (remote ip \"localhost:4242\"))";
        let s = profile_for(Network::Allowlist);
        assert!(s.contains("(deny network*)") && s.contains(allow), "{s}");
        let s = profile_for(Network::None);
        assert!(s.contains("(deny network*)") && !s.contains(allow), "{s}");
    }

    #[test]
    fn the_session_socket_is_reachable_in_the_hidden_folder() {
        let p = Policy {
            workdir: "/w".into(),
            deny: vec!["/h/.cfg/cortadis".into()],
            unix_sockets: vec!["/h/.cfg/cortadis/mcp/a/7/sock".into()],
            network: Network::None,
            ..Policy::default()
        };
        let s = profile(&p);
        let deny = "(deny network-outbound (remote unix-socket (subpath \"/h/.cfg/cortadis\")))";
        let allow = "(allow network-outbound (remote unix-socket (path-literal \"/h/.cfg/cortadis/mcp/a/7/sock\")))";
        assert!(s.find(deny).unwrap() < s.find(allow).unwrap(), "{s}");
    }

    #[test]
    fn ancestors_of_a_workdir_in_a_hidden_folder_show_metadata_only() {
        let p = Policy {
            workdir: "/h/.cfg/cortadis/worktrees/a".into(),
            write: vec!["/h/.cfg/cortadis/worktrees/a".into(), "/tmp".into()],
            deny: vec!["/h/.cfg/cortadis".into(), "/h/.ssh".into()],
            ..Policy::default()
        };
        let s = profile(&p);
        let allow = "(allow file-read-metadata (literal \"/h/.cfg/cortadis/worktrees\") (literal \"/h/.cfg/cortadis\"))";
        assert!(s.contains(allow), "{s}");
        // After the deny rules, so it wins over them; contents stay hidden.
        let deny = "(deny file-read* file-write* (require-all (subpath \"/h/.cfg/cortadis\") (require-not (subpath \"/h/.cfg/cortadis/worktrees/a\"))))";
        assert!(s.find(deny).unwrap() < s.find(allow).unwrap(), "{s}");
        assert!(
            !s.contains("(allow file-read-data") && !s.contains("(allow file-read*"),
            "{s}"
        );
        // Nothing to show when the workdir is outside every hidden folder.
        let p = Policy {
            workdir: "/w".into(),
            write: vec!["/w".into()],
            deny: vec!["/h/.cfg/cortadis".into()],
            ..Policy::default()
        };
        assert!(!profile(&p).contains("file-read-metadata"));
    }
}
