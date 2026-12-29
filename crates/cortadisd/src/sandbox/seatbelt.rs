//! macOS: Seatbelt through `/usr/bin/sandbox-exec` with a profile generated
//! from the [`Policy`]. Later rules win in SBPL, so the order below is the
//! precedence: writes are denied except the policy's write list, read-only
//! mounts and git hooks are carved back out, `.env*` files outside the
//! workdir and mounts are hidden, secret locations are hidden last.

use std::fmt::Write;
use std::path::Path;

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
            }
            for port in &p.loopback {
                let _ = writeln!(
                    s,
                    "(allow network-outbound (remote ip \"localhost:{port}\"))"
                );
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
    s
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
    fn loopback_ports_are_reachable_without_network() {
        for network in [Network::None, Network::Allowlist] {
            let p = Policy {
                workdir: "/tmp/w".into(),
                network,
                loopback: vec![4242],
                ..Policy::default()
            };
            let s = profile(&p);
            assert!(s.contains("(deny network*)"), "{s}");
            assert!(
                s.contains("(allow network-outbound (remote ip \"localhost:4242\"))"),
                "{s}"
            );
        }
    }
}
